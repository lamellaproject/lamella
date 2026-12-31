#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
namespace System.Text.Json
{
    /// <summary>Specifies how to handle comments in JSON input.</summary>
    public enum JsonCommentHandling : byte
    {
        /// <summary>Reject comments as invalid JSON.</summary>
        Disallow = 0,
        /// <summary>Read past comments without returning tokens for them.</summary>
        Skip = 1,
        /// <summary>Return each comment as a token.</summary>
        Allow = 2
    }

    /// <summary>Identifies the current token in a JSON input.</summary>
    public enum JsonTokenType : byte
    {
        /// <summary>The reader has no current token.</summary>
        None = 0,
        /// <summary>The opening brace of an object.</summary>
        StartObject = 1,
        /// <summary>The closing brace of an object.</summary>
        EndObject = 2,
        /// <summary>The opening bracket of an array.</summary>
        StartArray = 3,
        /// <summary>The closing bracket of an array.</summary>
        EndArray = 4,
        /// <summary>A quoted name and its following colon.</summary>
        PropertyName = 5,
        /// <summary>A line or block comment.</summary>
        Comment = 6,
        /// <summary>A quoted string value.</summary>
        String = 7,
        /// <summary>A number, including any fraction and exponent.</summary>
        Number = 8,
        /// <summary>The literal true.</summary>
        True = 9,
        /// <summary>The literal false.</summary>
        False = 10,
        /// <summary>The literal null.</summary>
        Null = 11
    }

    /// <summary>Controls which JSON inputs a reader accepts.</summary>
    public struct JsonReaderOptions
    {
        private bool _trailing;
        private bool _multiple;
        private JsonCommentHandling _comments;
        private int _maxDepth;

        /// <summary>Gets or sets whether a comma may follow the last item in an array or object.</summary>
        public bool AllowTrailingCommas
        {
#if JSON_READONLY_ACCESSORS
            readonly
#else
            [System.Runtime.CompilerServices.IsReadOnly]
#endif
            get { return _trailing; }
            set { _trailing = value; }
        }

        /// <summary>Gets or sets whether the input may contain zero or more top-level values.</summary>
#if LAMELLA_SURFACE_NET_9_0
        public
#else
        internal
#endif
        bool AllowMultipleValues
        {
#if JSON_READONLY_ACCESSORS
            readonly
#else
            [System.Runtime.CompilerServices.IsReadOnly]
#endif
            get { return _multiple; }
            set { _multiple = value; }
        }

        /// <summary>Gets or sets how the reader handles comments. The default rejects them.</summary>
        /// <exception cref="ArgumentOutOfRangeException">The value is outside the defined modes.</exception>
        public JsonCommentHandling CommentHandling
        {
#if JSON_READONLY_ACCESSORS
            readonly
#else
            [System.Runtime.CompilerServices.IsReadOnly]
#endif
            get { return _comments; }
            set
            {
                if ((byte)value > (byte)JsonCommentHandling.Allow)
                    throw new ArgumentOutOfRangeException("value",
                        "The JsonCommentHandling enum must be set to one of the supported values.");
                _comments = value;
            }
        }

        /// <summary>Gets or sets the nesting limit. Zero selects the default of 64 open arrays or objects.</summary>
        /// <exception cref="ArgumentOutOfRangeException">The value is negative.</exception>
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
}
#endif
