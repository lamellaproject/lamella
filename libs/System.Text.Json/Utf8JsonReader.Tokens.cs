#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        // RFC 8259 section 2 permits exactly four whitespace bytes.
        private static bool Space(byte b)
        {
            return b == ' ' || b == '\t' || b == '\r' || b == '\n';
        }

        private void WhiteSpace()
        {
            while (_used < _input.Length)
            {
                byte b = _input[_used];
                if (!Space(b)) break;
                _used++;
                if (b == '\n')
                {
                    _progress.Line++;
                    _progress.Column = 0;
                }
                else _progress.Column++;
            }
        }

        private bool Literal(string text, JsonTokenType kind)
        {
            int available = _input.Length - _used;
            for (int i = 1; i < text.Length; i++)
            {
                if (i == available && !_final) return false;
                if (i == available || _input[_used + i] != text[i])
#if LAMELLA_SURFACE_NETCORE_2_1
                    throw Error("'" + Encoding.UTF8.GetString(_input.Slice(_used)) +
#else
                    throw Error("'" + Encoding.UTF8.GetString(_input.Slice(_used).ToArray()) +
#endif
                        "' is an invalid JSON literal. Expected the literal '" + text + "'.", i);
            }
            return Token(kind, text.Length);
        }

        private static bool Digit(byte b)
        {
            return b >= '0' && b <= '9';
        }

        private bool RequireDigit(int index, bool fraction)
        {
            if (index == _input.Length)
            {
                if (!_final) return false;
                throw Error("Expected a digit ('0'-'9'), but instead reached end of data.", index - _used);
            }
            byte b = _input[index];
            if (!Digit(b))
                throw Error(Quote(b) + " is invalid within a number, immediately after a " +
                    (fraction ? "decimal point ('.')." : "sign character ('+' or '-').") +
                    " Expected a digit ('0'-'9').", index - _used);
            return true;
        }

        // RFC 8259 section 6 requires a single zero or a nonzero first
        // digit. Both optional parts require at least one digit of their own.
        private bool ReadNumber()
        {
            int i = _used;
            int end = _input.Length;
            if (_input[i] == '-')
            {
                i++;
                if (!RequireDigit(i, false)) return false;
            }
            if (_input[i] == '0')
            {
                i++;
                if (i < end && Digit(_input[i]))
                    throw Error("Invalid leading zero before " + Quote(_input[i]) + ".", i - _used);
            }
            else
            {
                do { i++; } while (i < end && Digit(_input[i]));
            }
            bool fraction = i < end && _input[i] == '.';
            if (fraction)
            {
                i++;
                if (!RequireDigit(i, true)) return false;
                do { i++; } while (i < end && Digit(_input[i]));
            }
            if (i < end && (_input[i] == 'e' || _input[i] == 'E'))
            {
                i++;
                if (i < end && (_input[i] == '-' || _input[i] == '+')) i++;
                if (!RequireDigit(i, false)) return false;
                do { i++; } while (i < end && Digit(_input[i]));
                fraction = false;
            }
            if (i == end)
            {
                if (!_final) return false;
                Token(JsonTokenType.Number, i - _used);
                if (_progress.Depth > 0)
                    throw Error(Quote(_input[i - 1]) + " is an invalid end of a number. Expected a delimiter.");
                return true;
            }
            byte b = _input[i];
            if (!Space(b) && b != ',' && b != ']' && b != '}' && b != '/')
                throw Error(Quote(b) + " is an invalid end of a number. Expected " +
                    (fraction ? "'E' or 'e'." : "a delimiter."), i - _used);
            return Token(JsonTokenType.Number, i - _used);
        }

        private static int Hex(byte b)
        {
            if (Digit(b)) return b - '0';
            if (b >= 'a' && b <= 'f') return b - 'a' + 10;
            if (b >= 'A' && b <= 'F') return b - 'A' + 10;
            return -1;
        }

        // RFC 8259 sections 7 and 8 separate escape syntax from Unicode
        // decoding. Retain the original bytes even for an unpaired surrogate.
        private bool ReadQuoted(bool name)
        {
            int i = _used + 1;
            int end = _input.Length;
            bool escaped = false;
            while (i < end)
            {
                byte b = _input[i];
                if (b == '"')
                {
                    _value = _input.Slice(_used + 1, i - _used - 1);
                    _escaped = escaped;
                    JsonTokenType previous = _progress.Token;
                    _progress.Token = JsonTokenType.String;
                    long column = _progress.Column;
                    long line = _progress.Line;
                    Advance(i - _used + 1);
                    if (!name) return true;
                    WhiteSpace();
                    if (_used == end)
                    {
                        if (_final) throw Error("Expected a value, but instead reached end of data.");
                        _progress.Line = line;
                        _progress.Column = column;
                        _progress.Token = previous;
                        _used = _start;
                        return false;
                    }
                    if (_input[_used] != ':')
                        throw Error(Quote(_input[_used]) + " is invalid after a property name. Expected a ':'.");
                    Advance(1);
                    _progress.Token = JsonTokenType.PropertyName;
                    return true;
                }
                if (b < 32)
                    throw Error(Quote(b) + " is invalid within a JSON string. The string should be correctly escaped.", i - _used);
                i++;
                if (b != '\\') continue;
                escaped = true;
                if (i == end) break;
                b = _input[i];
                if (b == 'u')
                {
                    i++;
                    for (int n = 0; n < 4 && i < end; n++)
                    {
                        if (Hex(_input[i]) < 0)
                            throw Error(Quote(_input[i]) + " is not a hex digit following '\\u' within a JSON string. The string should be correctly escaped.", i - _used);
                        i++;
                    }
                }
                else
                {
                    if (b != '"' && b != '\\' && b != '/' && b != 'b' && b != 'f' &&
                        b != 'n' && b != 'r' && b != 't')
                        throw Error(Quote(b) + " is an invalid escapable character within a JSON string. The string should be correctly escaped.", i - _used);
                    i++;
                }
            }
            if (!_final) return false;
            throw Error("Expected end of string, but instead reached end of data.", end - _used);
        }

        private bool ReadComment()
        {
            int end = _input.Length;
            int i = _used + 1;
            if (i == end && !_final) return false;
            if (i == end || (_input[i] != '/' && _input[i] != '*'))
            {
                if (_options.CommentHandling == JsonCommentHandling.Skip)
                    throw Error("'/' is an invalid start of a value.");
                if (i == end) throw Error("Unexpected end of data while reading a comment.");
                throw Error(Quote(_input[i]) + " is invalid after '/' at the beginning of the comment. Expected either '/' or '*'.");
            }
            bool line = _input[i] == '/';
            i++;
            int first = i;
            if (line)
            {
                while (i < end && _input[i] != '\r' && _input[i] != '\n')
                {
                    if (_input[i] == 0xE2 && end - i >= 3 && _input[i + 1] == 0x80 &&
                        (_input[i + 2] == 0xA8 || _input[i + 2] == 0xA9))
                        throw Error("Found invalid line or paragraph separator character while reading a comment.");
                    i++;
                }
                if (!_final && (i == end || (i + 1 == end && _input[i] == '\r'))) return false;
                if (_options.CommentHandling == JsonCommentHandling.Allow)
                    _value = _input.Slice(first, i - first);
                if (i == end) Advance(end - _used);
                else
                {
                    if (_input[i] == '\r' && i + 1 < end && _input[i + 1] == '\n') i++;
                    _used = i + 1;
                    _progress.Line++;
                    _progress.Column = 0;
                }
                return true;
            }

            int lines = 0;
            int lastLine = _used;
            while (i < end - 1)
            {
                if (_input[i] == '*' && _input[i + 1] == '/')
                {
                    if (_options.CommentHandling == JsonCommentHandling.Allow)
                        _value = _input.Slice(first, i - first);
                    _used = i + 2;
                    _progress.Line += lines;
                    if (lines > 0) _progress.Column = 0;
                    _progress.Column += _used - lastLine;
                    return true;
                }
                if (_input[i] == '\n')
                {
                    lines++;
                    lastLine = i + 1;
                }
                i++;
            }
            if (!_final) return false;
            throw Error("Expected end of comment, but instead reached end of data.");
        }
    }
}
#endif
