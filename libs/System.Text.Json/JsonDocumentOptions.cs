#if LAMELLA_SURFACE_NETCORE_2_1
namespace System.Text.Json
{
    /// <summary>Identifies the value held by a JSON element.</summary>
    public enum JsonValueKind : byte
    {
        /// <summary>The element has no value.</summary>
        Undefined = 0,
        /// <summary>A collection of named values.</summary>
        Object = 1,
        /// <summary>An ordered sequence of values.</summary>
        Array = 2,
        /// <summary>A quoted string.</summary>
        String = 3,
        /// <summary>A number with an optional fraction and exponent.</summary>
        Number = 4,
        /// <summary>The literal true.</summary>
        True = 5,
        /// <summary>The literal false.</summary>
        False = 6,
        /// <summary>The literal null.</summary>
        Null = 7
    }

    /// <summary>Controls the input accepted when parsing a JSON document.</summary>
    public struct JsonDocumentOptions
    {
        private bool _rejectDuplicates;
        private bool _trailing;
        private JsonCommentHandling _comments;
        private int _depth;

        /// <summary>Gets or sets whether the same name can occur more than once in an object. The default allows it.</summary>
#if LAMELLA_SURFACE_NET_10_0
        public
#else
        internal
#endif
        bool AllowDuplicateProperties
        {
            get { return !_rejectDuplicates; }
            set { _rejectDuplicates = !value; }
        }

        /// <summary>Gets or sets whether the last item in an object or array may have a following comma.</summary>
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

        /// <summary>Gets or sets whether to reject or skip comments. The default rejects them.</summary>
        /// <exception cref="ArgumentOutOfRangeException">The mode is neither Disallow nor Skip.</exception>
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
                if ((byte)value > (byte)JsonCommentHandling.Skip)
                    throw new ArgumentOutOfRangeException("value",
                        "Comments cannot be stored in a JsonDocument, only the Skip and Disallow comment handling modes are supported.");
                _comments = value;
            }
        }

        /// <summary>Gets or sets the limit on nested containers. Zero selects a limit of 64.</summary>
        /// <exception cref="ArgumentOutOfRangeException">The depth is negative.</exception>
        public int MaxDepth
        {
#if JSON_READONLY_ACCESSORS
            readonly
#else
            [System.Runtime.CompilerServices.IsReadOnly]
#endif
            get { return _depth; }
            set
            {
                if (value < 0) throw new ArgumentOutOfRangeException("value", "Max depth must be positive.");
                _depth = value;
            }
        }
    }
}
#endif
