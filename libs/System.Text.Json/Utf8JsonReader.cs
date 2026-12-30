#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
namespace System.Text.Json
{
    /// <summary>Reads one token at a time from a contiguous block of UTF-8 JSON.</summary>
    public ref partial struct Utf8JsonReader
    {
        private ReadOnlySpan<byte> _input;
        private JsonReaderOptions _options;
        private bool _final;
        private ReaderProgress _progress;
        private int _used;
        private int _start;
        private ReadOnlySpan<byte> _value;
        private bool _escaped;

        /// <summary>Starts or resumes reading. Include any unconsumed bytes at the start of the block.</summary>
        /// <param name="jsonData">The available input bytes.</param>
        /// <param name="isFinalBlock">True if the block ends the input.</param>
        /// <param name="state">The previous progress, or a default state for a new input.</param>
        public Utf8JsonReader(ReadOnlySpan<byte> jsonData, bool isFinalBlock, JsonReaderState state)
        {
            JsonReaderOptions options = state.Options;
            if (options.MaxDepth == 0) options.MaxDepth = DefaultMaxDepth;
            _options = options;
            _progress = state.Progress;
            _input = jsonData;
            _final = isFinalBlock;
            _used = 0;
            _start = 0;
            _value = default;
            _escaped = false;
        }

        /// <summary>Starts reading a complete JSON input.</summary>
        /// <param name="jsonData">All the input bytes.</param>
        /// <param name="options">The grammar and nesting limits to use.</param>
        public Utf8JsonReader(ReadOnlySpan<byte> jsonData, JsonReaderOptions options = default)
            : this(jsonData, true, new JsonReaderState(options)) { }

        /// <summary>Gets the number of bytes already consumed in this block.</summary>
        public readonly long BytesConsumed { get { return _used; } }

        /// <summary>Gets the number of containers surrounding the current token.</summary>
        public readonly int CurrentDepth
        {
            get
            {
                JsonTokenType kind = _progress.Token;
                if (kind == JsonTokenType.StartObject || kind == JsonTokenType.StartArray)
                    return _progress.Depth - 1;
                return _progress.Depth;
            }
        }

        /// <summary>Gets the progress needed to resume with a new block of bytes.</summary>
        public readonly JsonReaderState CurrentState
        {
            get { return new JsonReaderState(_options, _progress); }
        }

        /// <summary>Gets whether this block contains the end of the input.</summary>
        public readonly bool IsFinalBlock { get { return _final; } }

        /// <summary>Gets the starting byte offset of the current token in this block.</summary>
        public readonly long TokenStartIndex { get { return _start; } }

        /// <summary>Gets the current token kind, or None before the first token.</summary>
        public readonly JsonTokenType TokenType { get { return _progress.Token; } }

        /// <summary>Gets whether the current string or property name contains escapes.</summary>
        public readonly bool ValueIsEscaped { get { return _escaped; } }

        /// <summary>Gets the original token bytes, excluding quotes and comment delimiters.</summary>
        public readonly ReadOnlySpan<byte> ValueSpan { get { return _value; } }

        /// <summary>Advances to the next token.</summary>
        /// <returns>True for a token. False at the end of the input or when more bytes are needed.</returns>
        /// <exception cref="JsonException">The input violates the grammar or exceeds the depth limit.</exception>
        public bool Read()
        {
            _value = default;
            _escaped = false;
            WhiteSpace();
            JsonTokenType previous = _progress.Token;
            bool comment = previous == JsonTokenType.Comment;
            if (comment) previous = _progress.BeforeComment;
            bool comma = _progress.Comma;
            int restart = _used;
            long line = _progress.Line;
            long column = _progress.Column;
            bool pending = false;

            while (_used < _input.Length)
            {
                byte b = _input[_used];
                if (b == '/' && _options.CommentHandling != JsonCommentHandling.Disallow)
                {
                    if (_options.CommentHandling == JsonCommentHandling.Allow || !pending)
                        _start = _used;
                    if (!ReadComment()) break;
                    if (_options.CommentHandling == JsonCommentHandling.Allow)
                    {
                        _progress.BeforeComment = previous;
                        _progress.Comma = comma;
                        _progress.Token = JsonTokenType.Comment;
                        return true;
                    }
                    WhiteSpace();
                    continue;
                }

                _start = _used;
                bool first = previous == JsonTokenType.StartArray || previous == JsonTokenType.StartObject;
                bool property = previous == JsonTokenType.PropertyName && !comma;
                bool inObject = _progress.InObject;
                bool afterComment = comment && !pending;
                if (afterComment)
                {
                    if (previous == JsonTokenType.None || property) _progress.Token = previous;
                    else _progress.Token = inObject ? JsonTokenType.StartObject : JsonTokenType.StartArray;
                    if (b == ',' && (previous == JsonTokenType.None || first || comma))
                        throw Error("',' is an invalid start of a property name or value, after a comment.");
                    if (previous == JsonTokenType.None && (b == ']' || b == '}'))
                        throw Error(Quote(b) + " is invalid without a matching open.");
                }

                if (_progress.Depth == 0)
                {
                    if (previous != JsonTokenType.None && !_options.AllowMultipleValues)
                        throw Error(Quote(b) + " is invalid after a single JSON value. Expected end of data.");
                }
                else if (!comma && !first && (!property || afterComment) && b == ',')
                {
                    // RFC 8259 sections 4 and 5 put the comma between items.
                    // Retain it until the next item or comment is complete.
                    pending = true;
                    if (_used + 1 == _input.Length)
                    {
                        if (_final) throw MissingItem();
                        break;
                    }
                    Advance(1);
                    WhiteSpace();
                    comma = true;
                    continue;
                }
                else if (b == '/' && !comma)
                {
                    throw AfterValue(b);
                }
                else if ((b == '}' || b == ']') && (afterComment ||
                         (!property && (inObject == (b == '}') || (!comma && !first)))))
                {
                    if (inObject != (b == '}'))
                        throw Error(Quote(b) + " is invalid without a matching open.");
                    if (comma && !_options.AllowTrailingCommas)
                        throw Error("The JSON " + Container(inObject) +
                            " contains a trailing comma at the end which is not supported in this mode. Change the reader options.");
                    _progress.Close();
                    _progress.Comma = false;
                    return Token(inObject ? JsonTokenType.EndObject : JsonTokenType.EndArray, 1);
                }
                else if (!first && !property && !comma && !afterComment)
                {
                    throw AfterValue(b);
                }
                else if (inObject && !property)
                {
                    if (b != '"')
                        throw Error(Quote(b) + " is an invalid start of a property name. Expected a '\"'.");
                    if (!ReadQuoted(true)) break;
                    _progress.Comma = false;
                    return true;
                }

                if (!ReadValue(b))
                {
                    // Between top-level values, skipped comments belong
                    // to the next value until it can be read in full.
                    if (_progress.Depth == 0 && previous != JsonTokenType.None) pending = true;
                    break;
                }
                _progress.Comma = false;
                return true;
            }

            if (_final)
            {
                if (pending) throw MissingItem();
                if (_progress.Depth > 0)
                    throw Error("Expected depth to be zero at the end of the JSON payload. There is an open JSON object or array that should be closed.");
                if (_progress.Token == JsonTokenType.None && !_options.AllowMultipleValues)
                    throw Error("The input does not contain any JSON tokens. Expected the input to start with a valid JSON token, when isFinalBlock is true.");
            }
            if (pending)
            {
                _used = restart;
                _progress.Line = line;
                _progress.Column = column;
            }
            if (comment) _progress.Token = JsonTokenType.Comment;
            return false;
        }

        private bool ReadValue(byte b)
        {
            if (b == '{' || b == '[')
            {
                bool isObject = b == '{';
                if (_progress.Depth >= _options.MaxDepth)
                    throw Error("The maximum configured depth of " + _progress.Depth.ToString() +
                        " has been exceeded. Cannot read next JSON " + Container(isObject) + ".");
                _progress.Open(isObject);
                return Token(isObject ? JsonTokenType.StartObject : JsonTokenType.StartArray, 1);
            }
            if (b == '"') return ReadQuoted(false);
            if (b == 't') return Literal("true", JsonTokenType.True);
            if (b == 'f') return Literal("false", JsonTokenType.False);
            if (b == 'n') return Literal("null", JsonTokenType.Null);
            if (b == '-' || Digit(b)) return ReadNumber();
            throw Error(Quote(b) + " is an invalid start of a value.");
        }

        private static string Container(bool isObject)
        {
            return isObject ? "object" : "array";
        }

        private JsonException MissingItem()
        {
            return Error("Expected start of a property name or value, but instead reached end of data.");
        }

        private JsonException AfterValue(byte b)
        {
            return Error(Quote(b) + " is invalid after a value. Expected either ',', '}', or ']'.");
        }

        private JsonException Error(string reason, int offset = 0)
        {
            return new JsonReaderException(reason, _progress.Line, _progress.Column + offset);
        }

        private static string Quote(byte b)
        {
            if (b >= 32 && b < 127) return "'" + ((char)b).ToString() + "'";
            const string digits = "0123456789ABCDEF";
            return "'0x" + digits[b >> 4].ToString() + digits[b & 15].ToString() + "'";
        }

        private void Advance(int count)
        {
            _used += count;
            _progress.Column += count;
        }

        private bool Token(JsonTokenType kind, int count)
        {
            _value = _input.Slice(_used, count);
            _progress.Token = kind;
            Advance(count);
            return true;
        }

        /// <summary>Skips a property value or moves to the closing token of an array or object.</summary>
        /// <exception cref="InvalidOperationException">The current block is not final.</exception>
        /// <exception cref="JsonException">A skipped token is invalid or exceeds the depth limit.</exception>
        public void Skip()
        {
            if (!_final)
                throw new InvalidOperationException("Cannot skip tokens on partial JSON. Either get the whole payload and create a Utf8JsonReader instance where isFinalBlock is true or call TrySkip.");
            SkipValue();
        }

        /// <summary>Tries to skip the current property value, array or object.</summary>
        /// <returns>False if more input is needed. In that case the reader keeps its original position.</returns>
        /// <exception cref="JsonException">A skipped token is invalid or exceeds the depth limit.</exception>
        public bool TrySkip()
        {
            Utf8JsonReader saved = this;
            if (SkipValue()) return true;
            this = saved;
            return false;
        }

        private bool SkipValue()
        {
            if (TokenType == JsonTokenType.PropertyName && !Read()) return false;
            if (TokenType == JsonTokenType.StartArray || TokenType == JsonTokenType.StartObject)
            {
                int depth = _progress.Depth;
                while (_progress.Depth >= depth)
                    if (!Read()) return false;
            }
            return true;
        }
    }
}
#endif
