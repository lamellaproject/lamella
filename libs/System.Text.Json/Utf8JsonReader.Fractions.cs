#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#if LAMELLA_SURFACE_FLOAT || LAMELLA_SURFACE_DECIMAL
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        // ReadNumber checks the grammar in RFC 8259 section 6. Locate the
        // first significant digit and count digits on both sides of the
        // point. The last nonzero digit distinguishes a tie from a larger
        // fraction without keeping a copy of the token.
        private bool NumberParts(out int first, out int count, out int last, out int point)
        {
            if (TokenType != JsonTokenType.Number) throw WrongKind("number");
            first = 0;
            count = 0;
            last = 0;
            point = 0;
            int length = _value.Length;
            if (length == 0) return false;

            int i = _value[0] == '-' ? 1 : 0;
            int fraction = 0;
            bool afterPoint = false;
            while (i < length)
            {
                byte b = _value[i];
                if (b == '.') afterPoint = true;
                else if (Digit(b))
                {
                    if (afterPoint) fraction++;
                    if (count == 0 && b != '0') first = i;
                    if (count != 0 || b != '0') count++;
                    if (b != '0') last = count;
                }
                else break;
                i++;
            }

            long position = count - fraction;
            if (i < length)
            {
                i++;
                bool subtract = _value[i] == '-';
                if (subtract || _value[i] == '+') i++;
                long exponent = 0;
                // Beyond this bound even a full span of digits cannot
                // bring the result back into range.
                while (i < length && exponent <= 4294967295L)
                    exponent = exponent * 10 + (_value[i++] - '0');
                position += subtract ? -exponent : exponent;
            }
            if (position > int.MaxValue) point = int.MaxValue;
            else if (position < int.MinValue) point = int.MinValue;
            else point = (int)position;
            return true;
        }

        // Midpoint rounding counts zeros after the point even before
        // the first significant digit. The initial "0." and any sign
        // are outside that count.
        private int LastDigitPosition(int first, int last)
        {
            if (first <= 1) return last;
            return first - (_value[0] == '-' ? 3 : 2) + last;
        }

        private int NextDigit(ref int index)
        {
            if (_value[index] == '.') index++;
            return _value[index++] - '0';
        }
    }
}
#endif
#endif
