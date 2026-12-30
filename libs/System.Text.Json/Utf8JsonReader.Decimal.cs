#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0 && LAMELLA_SURFACE_DECIMAL
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        /// <summary>Reads the current number as a decimal.</summary>
        /// <returns>The decimal value, retaining the input scale where it fits.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The token has no value or the number is outside the Decimal range.</exception>
        public decimal GetDecimal()
        {
            decimal value;
            if (!TryGetDecimal(out value)) throw NumberFormat("Decimal");
            return value;
        }

        /// <summary>Tries to read the current number as a decimal.</summary>
        /// <param name="value">Receives the rounded decimal on success or zero on failure.</param>
        /// <returns>True if the number rounds to a representable decimal.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetDecimal(out decimal value)
        {
            int first, count, last, point;
            bool present = NumberParts(out first, out count, out last, out point);
            value = default;
            if (!present) return false;

            bool negative = _value[0] == '-';
            if (count == 0 || point < -28)
            {
                int scale = point < -28 ? 28 : -point;
                if (count == 0 && (point >= 0 || point == int.MinValue)) scale = 0;
                value = new decimal(0, 0, 0, negative, (byte)scale);
                return true;
            }
            if (point > 29) return false;

            // A decimal holds 96 bits and up to 28 fractional places.
            // Only a 29-digit coefficient can overflow. If it does, try
            // one fewer place, rounding from the original digits.
            int take = count > point ? count : point;
            if (take > point + 28) take = point + 28;
            if (take > 29) take = 29;
            while (take >= point)
            {
                int index = first;
                ulong low = 0;
                ulong middle = 0;
                ulong high = 0;
                for (int i = 0; i < take; i++)
                {
                    int digit = i < count ? NextDigit(ref index) : 0;
                    low = low * 10 + (uint)digit;
                    middle = middle * 10 + (low >> 32);
                    high = high * 10 + (middle >> 32);
                    low &= uint.MaxValue;
                    middle &= uint.MaxValue;
                }
                if (take < count)
                {
                    int next = NextDigit(ref index);
                    // A five in position 30 or later rounds up. Earlier
                    // positions use the even neighbor on an exact tie.
                    if (next > 5 || (next == 5 && (last > take + 1 || (low & 1) != 0 ||
                        LastDigitPosition(first, last) >= 30)))
                    {
                        low++;
                        middle += low >> 32;
                        high += middle >> 32;
                    }
                }
                if (high <= uint.MaxValue)
                {
                    value = new decimal(unchecked((int)low), unchecked((int)middle), unchecked((int)high),
                        negative, (byte)(take - point));
                    return true;
                }
                take--;
            }
            return false;
        }
    }
}
#endif
