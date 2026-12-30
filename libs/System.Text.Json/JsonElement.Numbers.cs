#if LAMELLA_SURFACE_NETCORE_2_1
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        // The document has already checked the grammar of the number.
        internal static Utf8JsonReader Number(ReadOnlySpan<byte> bytes)
        {
            Utf8JsonReader reader = default;
            reader._value = bytes;
            reader._progress.Token = JsonTokenType.Number;
            return reader;
        }
    }

    public readonly partial struct JsonElement
    {
        private Utf8JsonReader NumericValue()
        {
            Require(JsonValueKind.Number);
            return Utf8JsonReader.Number(Raw);
        }

        private static FormatException InvalidNumber()
        {
            return new FormatException("One of the identified items was in an invalid format.");
        }

        /// <summary>Reads the element as a signed 8-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public sbyte GetSByte()
        {
            sbyte value;
            if (!TryGetSByte(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a signed 8-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetSByte(out sbyte value)
        {
            return NumericValue().TryGetSByte(out value);
        }

        /// <summary>Reads the element as an unsigned 8-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public byte GetByte()
        {
            byte value;
            if (!TryGetByte(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as an unsigned 8-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetByte(out byte value)
        {
            return NumericValue().TryGetByte(out value);
        }

        /// <summary>Reads the element as a signed 16-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public short GetInt16()
        {
            short value;
            if (!TryGetInt16(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a signed 16-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetInt16(out short value)
        {
            return NumericValue().TryGetInt16(out value);
        }

        /// <summary>Reads the element as an unsigned 16-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public ushort GetUInt16()
        {
            ushort value;
            if (!TryGetUInt16(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as an unsigned 16-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetUInt16(out ushort value)
        {
            return NumericValue().TryGetUInt16(out value);
        }

        /// <summary>Reads the element as a signed 32-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public int GetInt32()
        {
            int value;
            if (!TryGetInt32(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a signed 32-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetInt32(out int value)
        {
            return NumericValue().TryGetInt32(out value);
        }

        /// <summary>Reads the element as an unsigned 32-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public uint GetUInt32()
        {
            uint value;
            if (!TryGetUInt32(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as an unsigned 32-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetUInt32(out uint value)
        {
            return NumericValue().TryGetUInt32(out value);
        }

        /// <summary>Reads the element as a signed 64-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public long GetInt64()
        {
            long value;
            if (!TryGetInt64(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a signed 64-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetInt64(out long value)
        {
            return NumericValue().TryGetInt64(out value);
        }

        /// <summary>Reads the element as an unsigned 64-bit integer.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the integer range or contains a fraction or exponent.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public ulong GetUInt64()
        {
            ulong value;
            if (!TryGetUInt64(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as an unsigned 64-bit integer.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the integer fits in the requested range.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetUInt64(out ulong value)
        {
            return NumericValue().TryGetUInt64(out value);
        }

#if LAMELLA_SURFACE_FLOAT
        /// <summary>Reads the element as a double-precision number.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number cannot be converted.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public double GetDouble()
        {
            double value;
            if (!TryGetDouble(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a double-precision number.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the number converts, including a result rounded to infinity.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetDouble(out double value)
        {
            return NumericValue().TryGetDouble(out value);
        }

        /// <summary>Reads the element as a single-precision number.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number cannot be converted.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public float GetSingle()
        {
            float value;
            if (!TryGetSingle(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a single-precision number.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the number converts, including a result rounded to infinity.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetSingle(out float value)
        {
            return NumericValue().TryGetSingle(out value);
        }
#endif

#if LAMELLA_SURFACE_DECIMAL
        /// <summary>Reads the element as a decimal number.</summary>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="FormatException">The number is outside the decimal range.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public decimal GetDecimal()
        {
            decimal value;
            if (!TryGetDecimal(out value)) throw InvalidNumber();
            return value;
        }

        /// <summary>Tries to read this value as a decimal number.</summary>
        /// <param name="value">Receives the result on success or zero on failure.</param>
        /// <returns>True if the number rounds to a representable decimal.</returns>
        /// <exception cref="InvalidOperationException">The element is not a number.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetDecimal(out decimal value)
        {
            return NumericValue().TryGetDecimal(out value);
        }
#endif
    }
}
#endif
