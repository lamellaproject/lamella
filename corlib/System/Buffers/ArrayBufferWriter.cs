#if LAMELLA_SURFACE_NETCORE_3_0
namespace System.Buffers
{
    /// <summary>Collects output in a growable array and exposes the written prefix without copying it.</summary>
    /// <typeparam name="T">The type of each array element.</typeparam>
    public sealed class ArrayBufferWriter<T> : IBufferWriter<T>
    {
        private const int MaxLength = 0x7FFFFFC7;
        private const string RangeError = "Value does not fall within the expected range.";
        private T[] _items;
        private int _count;

        /// <summary>Creates an empty writer that allocates space on the first request.</summary>
        public ArrayBufferWriter()
        {
            _items = EmptyMemoryArray<T>.Items;
        }

        /// <summary>Creates an empty writer with room for the specified number of elements.</summary>
        /// <param name="initialCapacity">The number of elements to allocate.</param>
        /// <exception cref="ArgumentException">The capacity is zero or negative.</exception>
        /// <exception cref="OutOfMemoryException">The array cannot be allocated.</exception>
        public ArrayBufferWriter(int initialCapacity)
        {
            if (initialCapacity <= 0) throw new ArgumentException(RangeError, "initialCapacity");
            if (initialCapacity > MaxLength) throw new OutOfMemoryException("Array dimensions exceeded supported range.");
            _items = new T[initialCapacity];
        }

        /// <summary>Gets the total number of elements the current array can hold.</summary>
        public int Capacity { get { return _items.Length; } }

        /// <summary>Gets the number of elements available without growing the array.</summary>
        public int FreeCapacity { get { return _items.Length - _count; } }

        /// <summary>Gets the number of committed elements.</summary>
        public int WrittenCount { get { return _count; } }

        /// <summary>Gets a read-only view of the committed elements in the current array.</summary>
        public ReadOnlyMemory<T> WrittenMemory { get { return new ReadOnlyMemory<T>(_items, 0, _count); } }

        /// <summary>Gets a read-only span over the committed elements in the current array.</summary>
        public ReadOnlySpan<T> WrittenSpan { get { return new ReadOnlySpan<T>(_items, 0, _count); } }

        /// <summary>Commits elements at the beginning of the available space.</summary>
        /// <param name="count">The number of elements written.</param>
        /// <exception cref="ArgumentException">The count is negative.</exception>
        /// <exception cref="InvalidOperationException">The count exceeds the free capacity.</exception>
        public void Advance(int count)
        {
            if (count < 0) throw new ArgumentException(RangeError, "count");
            if (count > FreeCapacity)
                throw new InvalidOperationException("Cannot advance past the end of the buffer, which has a size of " +
                    _items.Length.ToString() + ".");
            _count += count;
        }

        /// <summary>Erases the committed elements and reuses the array from the beginning.</summary>
        public void Clear()
        {
            Array.Clear(_items, 0, _count);
            _count = 0;
        }

#if LAMELLA_SURFACE_NET_8_0
        /// <summary>Starts writing at the beginning without erasing any array elements.</summary>
        public void ResetWrittenCount()
        {
            _count = 0;
        }
#endif

        /// <summary>Gets memory starting at the next unwritten element, growing the array as needed.</summary>
        /// <param name="sizeHint">The minimum space required, or zero for any nonempty region.</param>
        /// <returns>All available memory after the committed elements.</returns>
        /// <exception cref="ArgumentException">The hint is negative.</exception>
        /// <exception cref="OutOfMemoryException">The requested space cannot be allocated.</exception>
        public Memory<T> GetMemory(int sizeHint = 0)
        {
            EnsureSpace(sizeHint);
            return new Memory<T>(_items, _count, FreeCapacity);
        }

        /// <summary>Gets a span starting at the next unwritten element, growing the array as needed.</summary>
        /// <param name="sizeHint">The minimum space required, or zero for any nonempty span.</param>
        /// <returns>All available space after the committed elements.</returns>
        /// <exception cref="ArgumentException">The hint is negative.</exception>
        /// <exception cref="OutOfMemoryException">The requested space cannot be allocated.</exception>
        public Span<T> GetSpan(int sizeHint = 0)
        {
            EnsureSpace(sizeHint);
            return new Span<T>(_items, _count, FreeCapacity);
        }

        private void EnsureSpace(int sizeHint)
        {
            if (sizeHint < 0) throw new ArgumentException(RangeError, "sizeHint");
            if (sizeHint == 0) sizeHint = 1;
            if (sizeHint <= FreeCapacity) return;

            // Double the array or add the entire hint, whichever provides more space.
            // Only the written prefix must still fit when growth reaches the array limit.
            int extra = sizeHint > _items.Length ? sizeHint : _items.Length;
            if (_items.Length == 0 && extra < 256) extra = 256;
            if (sizeHint > MaxLength - _count)
                throw new OutOfMemoryException("Cannot allocate a buffer of size " +
                    ((long)_count + sizeHint).ToString() + ".");
            int length = extra > MaxLength - _items.Length ? MaxLength : _items.Length + extra;
            T[] larger = new T[length];
            Array.Copy(_items, 0, larger, 0, _items.Length);
            _items = larger;
        }
    }
}
#endif
