#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        private readonly InvalidOperationException WrongKind(string expected)
        {
            return new InvalidOperationException("Cannot get the value of a token type '" +
                _progress.Token.ToString() + "' as a " + expected + ".");
        }

        /// <summary>Reads the current true or false literal.</summary>
        /// <returns>The Boolean value of the literal.</returns>
        /// <exception cref="InvalidOperationException">The token is neither true nor false.</exception>
        public bool GetBoolean()
        {
            if (TokenType == JsonTokenType.True) return true;
            if (TokenType == JsonTokenType.False) return false;
            throw WrongKind("boolean");
        }

        private static FormatException NumberFormat(string type)
        {
            return new FormatException("Either the JSON value is not in a supported format, or is out of bounds for the " +
                type + " type.");
        }

        // Accumulate a magnitude so that the most negative signed value
        // fits. Only the integer part of the RFC 8259 section 6 grammar
        // qualifies, even if a fraction or exponent denotes a whole number.
        private bool Integer(ulong maximum, bool signed, out ulong bits)
        {
            if (TokenType != JsonTokenType.Number) throw WrongKind("number");
            bits = 0;
            int end = _value.Length;
            if (end == 0) return false;
            bool negative = _value[0] == '-';
            if (negative && !signed) return false;
            ulong magnitude = 0;
            for (int i = negative ? 1 : 0; i < end; i++)
            {
                byte b = _value[i];
                if (!Digit(b)) return false;
                uint digit = (uint)(b - '0');
                if (magnitude > 1844674407370955161UL ||
                    (magnitude == 1844674407370955161UL && digit > 5)) return false;
                magnitude = magnitude * 10UL + digit;
            }
            if (magnitude > (negative ? maximum + 1UL : maximum)) return false;
            bits = negative ? unchecked(0UL - magnitude) : magnitude;
            return true;
        }

        /// <summary>Tries to read the current number as a signed 8-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the SByte range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetSByte(out sbyte value)
        {
            ulong bits;
            bool ok = Integer((ulong)sbyte.MaxValue, true, out bits);
            value = unchecked((sbyte)bits);
            return ok;
        }

        /// <summary>Reads the current number as a signed 8-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the SByte range.</exception>
        public sbyte GetSByte()
        {
            sbyte value;
            if (!TryGetSByte(out value)) throw NumberFormat("SByte");
            return value;
        }

        /// <summary>Tries to read the current number as an unsigned 8-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the Byte range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetByte(out byte value)
        {
            ulong bits;
            bool ok = Integer(byte.MaxValue, false, out bits);
            value = unchecked((byte)bits);
            return ok;
        }

        /// <summary>Reads the current number as an unsigned 8-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the Byte range.</exception>
        public byte GetByte()
        {
            byte value;
            if (!TryGetByte(out value)) throw NumberFormat("Byte");
            return value;
        }

        /// <summary>Tries to read the current number as a signed 16-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the Int16 range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetInt16(out short value)
        {
            ulong bits;
            bool ok = Integer((ulong)short.MaxValue, true, out bits);
            value = unchecked((short)bits);
            return ok;
        }

        /// <summary>Reads the current number as a signed 16-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the Int16 range.</exception>
        public short GetInt16()
        {
            short value;
            if (!TryGetInt16(out value)) throw NumberFormat("Int16");
            return value;
        }

        /// <summary>Tries to read the current number as an unsigned 16-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the UInt16 range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetUInt16(out ushort value)
        {
            ulong bits;
            bool ok = Integer(ushort.MaxValue, false, out bits);
            value = unchecked((ushort)bits);
            return ok;
        }

        /// <summary>Reads the current number as an unsigned 16-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the UInt16 range.</exception>
        public ushort GetUInt16()
        {
            ushort value;
            if (!TryGetUInt16(out value)) throw NumberFormat("UInt16");
            return value;
        }

        /// <summary>Tries to read the current number as a signed 32-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the Int32 range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetInt32(out int value)
        {
            ulong bits;
            bool ok = Integer((ulong)int.MaxValue, true, out bits);
            value = unchecked((int)bits);
            return ok;
        }

        /// <summary>Reads the current number as a signed 32-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the Int32 range.</exception>
        public int GetInt32()
        {
            int value;
            if (!TryGetInt32(out value)) throw NumberFormat("Int32");
            return value;
        }

        /// <summary>Tries to read the current number as an unsigned 32-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the UInt32 range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetUInt32(out uint value)
        {
            ulong bits;
            bool ok = Integer(uint.MaxValue, false, out bits);
            value = unchecked((uint)bits);
            return ok;
        }

        /// <summary>Reads the current number as an unsigned 32-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the UInt32 range.</exception>
        public uint GetUInt32()
        {
            uint value;
            if (!TryGetUInt32(out value)) throw NumberFormat("UInt32");
            return value;
        }

        /// <summary>Tries to read the current number as a signed 64-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the Int64 range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetInt64(out long value)
        {
            ulong bits;
            bool ok = Integer((ulong)long.MaxValue, true, out bits);
            value = unchecked((long)bits);
            return ok;
        }

        /// <summary>Reads the current number as a signed 64-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the Int64 range.</exception>
        public long GetInt64()
        {
            long value;
            if (!TryGetInt64(out value)) throw NumberFormat("Int64");
            return value;
        }

        /// <summary>Tries to read the current number as an unsigned 64-bit integer.</summary>
        /// <param name="value">Receives the integer on success or zero on failure.</param>
        /// <returns>True for integer syntax within the UInt64 range.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        public bool TryGetUInt64(out ulong value)
        {
            ulong bits;
            bool ok = Integer(ulong.MaxValue, false, out bits);
            value = bits;
            return ok;
        }

        /// <summary>Reads the current number as an unsigned 64-bit integer.</summary>
        /// <returns>The integer value.</returns>
        /// <exception cref="InvalidOperationException">The token is not a number.</exception>
        /// <exception cref="FormatException">The number has a fraction or exponent, or is outside the UInt64 range.</exception>
        public ulong GetUInt64()
        {
            ulong value;
            if (!TryGetUInt64(out value)) throw NumberFormat("UInt64");
            return value;
        }
    }
}
#endif
