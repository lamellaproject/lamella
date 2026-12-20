// Lamella managed corlib (from scratch). -- System.Range
#if LAMELLA_SURFACE_NETCORE_3_0
namespace System
{
    /// <summary>A part of a sequence, from its start position up to and not including its end position.</summary>
    public readonly struct Range : IEquatable<Range>
    {
        private readonly Index _start;
        private readonly Index _end;

        /// <summary>The part from <paramref name="start"/> up to <paramref name="end"/>.</summary>
        public Range(Index start, Index end)
        {
            _start = start;
            _end = end;
        }

        /// <summary>The position of the first element.</summary>
        public Index Start { get { return _start; } }

        /// <summary>The position after the last element.</summary>
        public Index End { get { return _end; } }

        /// <summary>The part from <paramref name="start"/> to the end of the sequence.</summary>
        public static Range StartAt(Index start) { return new Range(start, Index.End); }

        /// <summary>The part from the start of the sequence up to <paramref name="end"/>.</summary>
        public static Range EndAt(Index end) { return new Range(Index.Start, end); }

        /// <summary>The whole sequence.</summary>
        public static Range All { get { return new Range(Index.Start, Index.End); } }

        /// <summary>Whether <paramref name="value"/> is a <see cref="Range"/> with the same two positions.</summary>
        public override bool Equals(object value) { return value is Range && Equals((Range)value); }

        /// <summary>Whether <paramref name="other"/> has the same two positions.</summary>
        public bool Equals(Range other) { return _start.Equals(other._start) && _end.Equals(other._end); }

        public override int GetHashCode()
        {
            return unchecked(_start.GetHashCode() * 31 + _end.GetHashCode());
        }

        /// <summary>The two positions with <c>..</c> between them.</summary>
        public override string ToString() { return _start.ToString() + ".." + _end.ToString(); }

        internal void Measure(int length, out int start, out int count)
        {
            start = _start.GetOffset(length);
            int end = _end.GetOffset(length);
            if (unchecked((uint)end > (uint)length || (uint)start > (uint)end)) throw new ArgumentOutOfRangeException("length");
            count = end - start;
        }

#if LAMELLA_SURFACE_TUPLES
        /// <summary>Where the part begins in a sequence of <paramref name="length"/> elements, and how many it has.</summary>
        /// <exception cref="ArgumentOutOfRangeException">The part is not inside such a sequence.</exception>
        public ValueTuple<int, int> GetOffsetAndLength(int length)
        {
            int start, count;
            Measure(length, out start, out count);
            return new ValueTuple<int, int>(start, count);
        }
#endif
    }
}
#endif
