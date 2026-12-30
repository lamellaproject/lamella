#if LAMELLA_SURFACE_NETCORE_2_1
namespace System
{
    // Boxed writable and read-only views compare by the same identity. The empty
    // array for T distinguishes element types even when both views have no storage.
    internal interface IMemoryWindow
    {
        bool Matches(object array, int start, int length, object elementKey);
    }

    internal static class MemoryWindow
    {
        internal static void CheckSlice(int start, int length, int extent)
        {
            // Subtract the count before adding the offset of the enclosing view.
            if (start < 0 || length < 0 || start > extent - length)
                throw new ArgumentOutOfRangeException("start");
        }

        internal static void TooShort()
        {
            throw new ArgumentException("Destination is too short.", "destination");
        }

        internal static bool Same(object obj, object array, int start, int length, object elementKey)
        {
            IMemoryWindow other = obj as IMemoryWindow;
            return other != null && other.Matches(array, start, length, elementKey);
        }

        internal static int Hash(object array, int start, int length)
        {
            if (array == null) return 0;
            // Only the identity and bounds are stable across writes through another view.
            return unchecked((array.GetHashCode() * 31 + start) * 31 + length);
        }

        internal static string Format(Array array, int start, int length, string prefix, Type element)
        {
            if (element == typeof(char))
                return length == 0 ? "" : new string((char[])array, start, length);
#if LAMELLA_SURFACE_REFLECTION
            string name = element.Name;
#else
            // FullName includes the enclosing type, namespace and generic arguments.
            string full = element.FullName;
            int first = 0;
            int end = 0;
            while (end < full.Length && full[end] != '[')
            {
                if (full[end] == '.' || full[end] == '+') first = end + 1;
                end++;
            }
            // Keep any array ranks after the type arguments.
            int suffix = full.Length;
            while (suffix > end && full[suffix - 1] == ']')
            {
                int bracket = suffix - 2;
                while (full[bracket] == ',') bracket--;
                if (full[bracket] != '[') break;
                suffix = bracket;
            }
            string name = full.Substring(first, end - first) + full.Substring(suffix);
#endif
            return prefix + name + ">[" + length.ToString() + "]";
        }
    }

    internal static class EmptyMemoryArray<T>
    {
        internal static readonly T[] Items = new T[0];

        // This array always has the declared element type, even for a default
        // view or one backed by an array of a more specific reference type.
        internal static Type ElementType
        {
            get { return Lamella.Runtime.ArrayAccess.ElementType(Items); }
        }
    }

    /// <summary>Represents a writable part of an array that can be kept in a field.</summary>
    /// <typeparam name="T">The type of each element.</typeparam>
    public readonly struct Memory<T> : IEquatable<Memory<T>>, IMemoryWindow
    {
        private readonly T[] _items;
        private readonly int _start;
        private readonly int _length;

        /// <summary>Creates a view of an entire array.</summary>
        /// <param name="array">The array to share, or null for an empty view.</param>
        /// <exception cref="ArrayTypeMismatchException">The array requires a more specific reference type.</exception>
        public Memory(T[] array) : this(array, 0, array == null ? 0 : array.Length) { }

        /// <summary>Creates a view of a contiguous part of an array.</summary>
        /// <param name="array">The array to share, or null for the empty view at offset zero.</param>
        /// <param name="start">The zero-based offset in the array.</param>
        /// <param name="length">The number of elements to include.</param>
        /// <exception cref="ArrayTypeMismatchException">The array requires a more specific reference type.</exception>
        /// <exception cref="ArgumentOutOfRangeException">The range lies outside the array.</exception>
        public Memory(T[] array, int start, int length)
        {
            if (array != null)
            {
                if (array.Length != 0) RequireWritable(ref array[0]);
                else if (array is object[] && !Lamella.Runtime.ArrayAccess.CanWriteAs(array, EmptyMemoryArray<T>.ElementType))
                    throw new ArrayTypeMismatchException("Attempted to access an element as a type incompatible with the array.");
            }
            SpanWindow.Check(start, length, array == null ? 0 : array.Length);
            _items = array;
            _start = start;
            _length = length;
        }

        // Taking a writable reference checks the actual element type before the range check.
        // No element value is read or changed. A covariant array may only be read as T[].
        private static void RequireWritable(ref T element) { }

        /// <summary>Gets a view with no backing array.</summary>
        public static Memory<T> Empty { get { return default(Memory<T>); } }

        /// <summary>Gets the number of elements in this view.</summary>
        public int Length { get { return _length; } }

        /// <summary>Indicates whether the view contains zero elements.</summary>
        public bool IsEmpty { get { return _length == 0; } }

        /// <summary>Gets a writable span over the same elements.</summary>
        public Span<T> Span { get { return new Span<T>(_items, _start, _length); } }

        /// <summary>Creates a writable view of an entire array without copying it.</summary>
        /// <param name="array">The array to share, or null for an empty view.</param>
        /// <exception cref="ArrayTypeMismatchException">The array requires a more specific reference type.</exception>
        public static implicit operator Memory<T>(T[] array)
        {
            return new Memory<T>(array);
        }

        /// <summary>Shares the same range through a read-only view.</summary>
        /// <param name="memory">The writable view to share.</param>
        public static implicit operator ReadOnlyMemory<T>(Memory<T> memory)
        {
            return new ReadOnlyMemory<T>(memory._items, memory._start, memory._length);
        }

        /// <summary>Returns the part of this view from an offset to its end.</summary>
        /// <param name="start">The offset relative to this view.</param>
        /// <exception cref="ArgumentOutOfRangeException">The offset is negative or exceeds the length.</exception>
        public Memory<T> Slice(int start)
        {
            MemoryWindow.CheckSlice(start, 0, _length);
            return new Memory<T>(_items, _start + start, _length - start);
        }

        /// <summary>Returns a part of this view without copying its elements.</summary>
        /// <param name="start">The offset relative to this view.</param>
        /// <param name="length">The number of elements to include.</param>
        /// <exception cref="ArgumentOutOfRangeException">The range lies outside this view.</exception>
        public Memory<T> Slice(int start, int length)
        {
            SpanWindow.Check(start, length, _length);
            return new Memory<T>(_items, _start + start, length);
        }

        /// <summary>Copies all elements, preserving their original values when the ranges overlap.</summary>
        /// <param name="destination">The view to receive the elements at its beginning.</param>
        /// <exception cref="ArgumentException">The destination is too short.</exception>
        public void CopyTo(Memory<T> destination)
        {
            if (!TryCopyTo(destination)) MemoryWindow.TooShort();
        }

        /// <summary>Copies all elements if they fit, allowing overlapping ranges.</summary>
        /// <param name="destination">The view to receive the elements at its beginning.</param>
        /// <returns>True on success, or false without writing if the destination is too short.</returns>
        public bool TryCopyTo(Memory<T> destination)
        {
            if (destination.Length < _length) return false;
            destination.Span.CopyFrom(_items, _start, _length);
            return true;
        }

        /// <summary>Returns an array containing a copy of the elements in this view.</summary>
        public T[] ToArray()
        {
            if (_length == 0) return EmptyMemoryArray<T>.Items;
            return Span.ToArray();
        }

        /// <summary>Tests whether two views have the same array, offset and length.</summary>
        /// <param name="other">The view to compare.</param>
        public bool Equals(Memory<T> other)
        {
            return _items == other._items && _start == other._start && _length == other._length;
        }

        /// <summary>Tests whether an object holds a writable or read-only view of this same array range.</summary>
        /// <param name="obj">The object to compare.</param>
#if LAMELLA_SURFACE_NETCORE_3_0
        public override bool Equals([Diagnostics.CodeAnalysis.NotNullWhen(true)] object obj)
#else
        public override bool Equals(object obj)
#endif
        {
            return MemoryWindow.Same(obj, _items, _start, _length, EmptyMemoryArray<T>.Items);
        }

        bool IMemoryWindow.Matches(object array, int start, int length, object elementKey)
        {
            return array == _items && start == _start && length == _length && elementKey == EmptyMemoryArray<T>.Items;
        }

        /// <summary>Returns a hash of the backing array identity and the bounds of this view.</summary>
        public override int GetHashCode()
        {
            return MemoryWindow.Hash(_items, _start, _length);
        }

        /// <summary>Returns the characters in this view for a character array, or the
        /// writable view's type, element name and length for other element types.</summary>
        public override string ToString()
        {
            return MemoryWindow.Format(_items, _start, _length, "System.Memory<", EmptyMemoryArray<T>.ElementType);
        }
    }

    /// <summary>Represents a storable array range. Changes through other views remain visible.</summary>
    /// <typeparam name="T">The type of each element.</typeparam>
    public readonly struct ReadOnlyMemory<T> : IEquatable<ReadOnlyMemory<T>>, IMemoryWindow
    {
        private readonly T[] _items;
        private readonly int _start;
        private readonly int _length;

        /// <summary>Creates a read-only view of an entire array.</summary>
        /// <param name="array">The array to share, or null for an empty view.</param>
        public ReadOnlyMemory(T[] array) : this(array, 0, array == null ? 0 : array.Length) { }

        /// <summary>Creates a read-only view of a contiguous part of an array.</summary>
        /// <param name="array">The array to share, or null for the empty view at offset zero.</param>
        /// <param name="start">The zero-based offset in the array.</param>
        /// <param name="length">The number of elements to include.</param>
        /// <exception cref="ArgumentOutOfRangeException">The range lies outside the array.</exception>
        public ReadOnlyMemory(T[] array, int start, int length)
        {
            SpanWindow.Check(start, length, array == null ? 0 : array.Length);
            _items = array;
            _start = start;
            _length = length;
        }

        /// <summary>Gets a view with no backing array.</summary>
        public static ReadOnlyMemory<T> Empty { get { return default(ReadOnlyMemory<T>); } }

        /// <summary>Gets the number of elements in this view.</summary>
        public int Length { get { return _length; } }

        /// <summary>Indicates whether the view contains zero elements.</summary>
        public bool IsEmpty { get { return _length == 0; } }

        /// <summary>Gets a read-only span over the same elements.</summary>
        public ReadOnlySpan<T> Span { get { return new ReadOnlySpan<T>(_items, _start, _length); } }

        /// <summary>Creates a read-only view of an entire array without copying it.</summary>
        /// <param name="array">The array to share, or null for an empty view.</param>
        public static implicit operator ReadOnlyMemory<T>(T[] array)
        {
            return new ReadOnlyMemory<T>(array);
        }

        /// <summary>Returns the part of this view from an offset to its end.</summary>
        /// <param name="start">The offset relative to this view.</param>
        /// <exception cref="ArgumentOutOfRangeException">The offset is negative or exceeds the length.</exception>
        public ReadOnlyMemory<T> Slice(int start)
        {
            MemoryWindow.CheckSlice(start, 0, _length);
            return new ReadOnlyMemory<T>(_items, _start + start, _length - start);
        }

        /// <summary>Returns a part of this view without copying its elements.</summary>
        /// <param name="start">The offset relative to this view.</param>
        /// <param name="length">The number of elements to include.</param>
        /// <exception cref="ArgumentOutOfRangeException">The range lies outside this view.</exception>
        public ReadOnlyMemory<T> Slice(int start, int length)
        {
            MemoryWindow.CheckSlice(start, length, _length);
            return new ReadOnlyMemory<T>(_items, _start + start, length);
        }

        /// <summary>Copies all elements, preserving their original values when the ranges overlap.</summary>
        /// <param name="destination">The view to receive the elements at its beginning.</param>
        /// <exception cref="ArgumentException">The destination is too short.</exception>
        public void CopyTo(Memory<T> destination)
        {
            if (!TryCopyTo(destination)) MemoryWindow.TooShort();
        }

        /// <summary>Copies all elements if they fit, allowing overlapping ranges.</summary>
        /// <param name="destination">The view to receive the elements at its beginning.</param>
        /// <returns>True on success, or false without writing if the destination is too short.</returns>
        public bool TryCopyTo(Memory<T> destination)
        {
            if (destination.Length < _length) return false;
            destination.Span.CopyFrom(_items, _start, _length);
            return true;
        }

        /// <summary>Returns an array containing a copy of the elements in this view.</summary>
        public T[] ToArray()
        {
            if (_length == 0) return EmptyMemoryArray<T>.Items;
            return Span.ToArray();
        }

        /// <summary>Tests whether two views have the same array, offset and length.</summary>
        /// <param name="other">The view to compare.</param>
        public bool Equals(ReadOnlyMemory<T> other)
        {
            return _items == other._items && _start == other._start && _length == other._length;
        }

        /// <summary>Tests whether an object holds a writable or read-only view of this same array range.</summary>
        /// <param name="obj">The object to compare.</param>
#if LAMELLA_SURFACE_NETCORE_3_0
        public override bool Equals([Diagnostics.CodeAnalysis.NotNullWhen(true)] object obj)
#else
        public override bool Equals(object obj)
#endif
        {
            return MemoryWindow.Same(obj, _items, _start, _length, EmptyMemoryArray<T>.Items);
        }

        bool IMemoryWindow.Matches(object array, int start, int length, object elementKey)
        {
            return array == _items && start == _start && length == _length && elementKey == EmptyMemoryArray<T>.Items;
        }

        /// <summary>Returns a hash of the backing array identity and the bounds of this view.</summary>
        public override int GetHashCode()
        {
            return MemoryWindow.Hash(_items, _start, _length);
        }

        /// <summary>Returns the characters in this view for a character array, or the
        /// read-only view's type, element name and length for other element types.</summary>
        public override string ToString()
        {
            return MemoryWindow.Format(_items, _start, _length, "System.ReadOnlyMemory<", EmptyMemoryArray<T>.ElementType);
        }
    }
}
#endif
