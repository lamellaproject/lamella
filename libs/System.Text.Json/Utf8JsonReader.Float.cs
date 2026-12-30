#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0 && LAMELLA_SURFACE_FLOAT
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        /// <summary>Reads the current number as a double-precision value.</summary>
        /// <returns>The rounded value, including signed zero or infinity at the limits.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The token has no numeric value.</exception>
        public double GetDouble()
        {
            double value;
            if (!TryGetDouble(out value)) throw NumberFormat("Double");
            return value;
        }

        /// <summary>Tries to read the current number as a double-precision value.</summary>
        /// <param name="value">Receives the rounded value on success or zero on failure.</param>
        /// <returns>True if the token has a numeric value, including a number that rounds to infinity.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetDouble(out double value)
        {
            return TryBinary(false, out value);
        }

        /// <summary>Reads the current number as a single-precision value.</summary>
        /// <returns>The rounded value, including signed zero or infinity at the limits.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The token has no numeric value.</exception>
        public float GetSingle()
        {
            float value;
            if (!TryGetSingle(out value)) throw NumberFormat("Single");
            return value;
        }

        /// <summary>Tries to read the current number as a single-precision value.</summary>
        /// <param name="value">Receives the rounded value on success or zero on failure.</param>
        /// <returns>True if the token has a numeric value, including a number that rounds to infinity.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetSingle(out float value)
        {
            double number;
            bool ok = TryBinary(true, out number);
            value = (float)number;
            return ok;
        }

        private bool TryBinary(bool single, out double value)
        {
            int first, count, last, point;
            bool present = NumberParts(out first, out count, out last, out point);
            value = 0;
            if (!present) return false;

            double magnitude = 0;
            if (count != 0 && point >= (single ? -45 : -323))
            {
                if (point > (single ? 39 : 309)) magnitude = double.PositiveInfinity;
                else magnitude = BinaryMagnitude(single, first, count, last, point);
            }
            value = _value[0] == '-' ? -magnitude : magnitude;
            return true;
        }

        private double BinaryMagnitude(bool single, int first, int count, int last, int point)
        {
            // Short sensor readings need only one rounded operation. Both
            // the coefficient and the power of ten fit the target precision.
            int limit = single ? 10 : 22;
            int power = point - last;
            if (last <= (single ? 7 : 15) && power >= -limit && power <= limit)
            {
                long digits = 0;
                for (int i = 0; i < last; i++) digits = digits * 10 + NextDigit(ref first);
                double factor = 1;
                int places = power < 0 ? -power : power;
                for (int i = 0; i < places; i++) factor *= 10;
                if (single)
                    return power < 0 ? (float)digits / (float)factor : (float)digits * (float)factor;
                return power < 0 ? digits / factor : digits * factor;
            }

            // Choose a shift from the smallest number in this decimal
            // decade. The fixed-point approximation to log2(10) leaves
            // at least one rounding bit. Stop at half the smallest
            // subnormal so the same rule covers gradual underflow.
            int precision = single ? 24 : 53;
            int bias = single ? 127 : 1023;
            int shift = precision + 1 - (((point - 1) * 217706) >> 16);
            if (shift > precision + bias - 1) shift = precision + bias - 1;
            bool tail;
            long bits = ScaledInteger(first, last, point, shift, out tail);
            while (bits >= (1L << (precision + 1)))
            {
                if ((bits & 1) != 0) tail = true;
                bits >>= 1;
                shift--;
            }

            // Beyond 19 coefficient digits two forms of midpoint round
            // up even when the lower value is even. One reaches the last
            // decimal place needed for a binary midpoint. The other
            // spells an integer with fractional zeros.
            if (count > 19 && (LastDigitPosition(first, last) >= (single ? 113 : 768) ||
                (count > point && last <= point)))
                tail = true;

            // Round once, at the destination precision. Adding the
            // significand also carries its leading bit into the exponent.
            if ((bits & 1) != 0 && (tail || (bits & 2) != 0)) bits++;
            bits >>= 1;
            int exponent = precision - shift + bias - 1;
            if (exponent >= 2 * bias) return double.PositiveInfinity;
            bits += (long)exponent << (precision - 1);
            if (!single) return BitConverter.Int64BitsToDouble(bits);
#if LAMELLA_SURFACE_NETCORE_2_0
            return BitConverter.Int32BitsToSingle((int)bits);
#else
            return BitConverter.ToSingle(BitConverter.GetBytes((int)bits), 0);
#endif
        }

        // For a left shift by k, move the decimal point k places right
        // and divide by 5^k. For a right shift, divide by a power of two.
        // In both cases a discarded fraction can affect a tie but cannot
        // change the integer quotient. At most 768 decimal digits are
        // needed even at the bottom of the double-precision range.
        private long ScaledInteger(int first, int last, int point, int shift, out bool tail)
        {
            const int radix = 1000000000;
            int take = shift > 0 ? point + shift : point;
            tail = last > take;
            int[] words = new int[(take + 8) / 9];
            for (int i = 0; i < take; i++)
            {
                int digit = i < last ? NextDigit(ref first) : 0;
                int index = (take - 1 - i) / 9;
                words[index] = words[index] * 10 + digit;
            }

            // Each divisor and each base-ten group fit in 30 bits.
            // A 64-bit dividend holds the remainder and the next group.
            int top = words.Length - 1;
            int remaining = shift < 0 ? -shift : shift;
            int factor = shift < 0 ? 2 : 5;
            while (remaining != 0)
            {
                int divisor = 1;
                while (remaining != 0 && divisor <= radix / factor)
                {
                    divisor *= factor;
                    remaining--;
                }
                long remainder = 0;
                for (int i = top; i >= 0; i--)
                {
                    long dividend = remainder * radix + words[i];
                    int quotient = (int)(dividend / divisor);
                    words[i] = quotient;
                    remainder = dividend - (long)quotient * divisor;
                }
                if (remainder != 0) tail = true;
                while (top > 0 && words[top] == 0) top--;
            }

            long result = 0;
            for (int i = top; i >= 0; i--) result = result * radix + words[i];
            return result;
        }
    }
}
#endif
