// Lamella managed corlib (from scratch). -- System.Index
#if LAMELLA_SURFACE_NETCORE_3_0
namespace System
{
    /// <summary>A position in a sequence, counted from its start or, for <c>^n</c>, from its end.</summary>
    public readonly struct Index : IEquatable<Index>
    {
        private readonly int _value;

        private Index(int value) { _value = value; }

        /// <summary>The position <paramref name="value"/> from the start, or from the end when
        /// <paramref name="fromEnd"/> is true.</summary>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="value"/> is negative.</exception>
        public Index(int value, bool fromEnd = false)
        {
            if (value < 0) throw Negative();
            _value = fromEnd ? ~value : value;
        }

        private static Exception Negative()
        {
            return new ArgumentOutOfRangeException("value", "Non-negative number required.");
        }

        /// <summary>The position before the first element.</summary>
        public static Index Start { get { return new Index(0); } }

        /// <summary>The position after the last element, <c>^0</c>.</summary>
        public static Index End { get { return new Index(~0); } }

        /// <summary>The position <paramref name="value"/> from the start.</summary>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="value"/> is negative.</exception>
        public static Index FromStart(int value)
        {
            if (value < 0) throw Negative();
            return new Index(value);
        }

        /// <summary>The position <paramref name="value"/> from the end.</summary>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="value"/> is negative.</exception>
        public static Index FromEnd(int value)
        {
            if (value < 0) throw Negative();
            return new Index(~value);
        }

        /// <summary>How far the position is from the end it is counted from.</summary>
        public int Value { get { return _value < 0 ? ~_value : _value; } }

        /// <summary>Whether the position is counted from the end.</summary>
        public bool IsFromEnd { get { return _value < 0; } }

        /// <summary>The position as a distance from the start of a sequence of <paramref name="length"/> elements. Nothing
        /// is checked: the answer can lie outside the sequence.</summary>
        public int GetOffset(int length)
        {
            return _value < 0 ? unchecked(length + _value + 1) : _value;
        }

        /// <summary>Whether <paramref name="value"/> is an <see cref="Index"/> for the same position, counted from the same
        /// end.</summary>
        public override bool Equals(object value) { return value is Index && _value == ((Index)value)._value; }

        /// <summary>Whether <paramref name="other"/> is the same position, counted from the same end.</summary>
        public bool Equals(Index other) { return _value == other._value; }

        public override int GetHashCode() { return _value; }

        /// <summary>The position <paramref name="value"/> from the start.</summary>
        public static implicit operator Index(int value) { return FromStart(value); }

        /// <summary>The value, after a <c>^</c> for a position from the end.</summary>
        public override string ToString()
        {
            return _value < 0 ? "^" + (~_value).ToString() : _value.ToString();
        }
    }
}
#endif
