// Lamella managed corlib (from scratch). -- System.Span<T> and System.ReadOnlySpan<T>
#if LAMELLA_SURFACE_SPAN
namespace System
{
    internal sealed class SpanWindow
    {
        internal static void Check(int start, int length, int extent)
        {
            if (start < 0 || length < 0 || start > extent - length)
            {
                throw new ArgumentOutOfRangeException();
            }
        }
    }

    public readonly ref struct Span<T>
    {
        private readonly T[] _items;
        private readonly int _start;
        private readonly int _length;

        /// <summary>Creates a span over the whole of <paramref name="array"/>.</summary>
        public Span(T[] array)
        {
            if (array == null)
            {
                _items = null;
                _start = 0;
                _length = 0;
                return;
            }
            _items = array;
            _start = 0;
            _length = array.Length;
        }

        /// <summary>Creates a span over <paramref name="length"/> elements of
        /// <paramref name="array"/> beginning at <paramref name="start"/>.</summary>
        public Span(T[] array, int start, int length)
        {
            if (array == null)
            {
                if (start != 0 || length != 0)
                {
                    throw new ArgumentOutOfRangeException();
                }
                _items = null;
                _start = 0;
                _length = 0;
                return;
            }
            SpanWindow.Check(start, length, array.Length);
            _items = array;
            _start = start;
            _length = length;
        }

        /// <summary>A span over the whole of <paramref name="array"/>; a null array is an empty
        /// span.</summary>
        public static implicit operator Span<T>(T[] array)
        {
            return new Span<T>(array);
        }

        /// <summary>A read-only view of <paramref name="span"/>'s elements.</summary>
        public static implicit operator ReadOnlySpan<T>(Span<T> span)
        {
            return new ReadOnlySpan<T>(span._items, span._start, span._length);
        }

        /// <summary>The number of elements in this span.</summary>
        public int Length { get { return _length; } }

        /// <summary>Whether this span is empty.</summary>
        public bool IsEmpty { get { return _length == 0; } }

        /// <summary>The element at <paramref name="index"/>, by reference.</summary>
        public ref T this[int index]
        {
            get
            {
                if (index < 0 || index >= _length)
                {
                    throw new IndexOutOfRangeException();
                }
                return ref _items[_start + index];
            }
        }

        /// <summary>The rest of this span from <paramref name="start"/>.</summary>
        public Span<T> Slice(int start)
        {
            if (start < 0 || start > _length)
            {
                throw new ArgumentOutOfRangeException();
            }
            return new Span<T>(_items, _start + start, _length - start);
        }

        /// <summary><paramref name="length"/> elements of this span beginning at
        /// <paramref name="start"/>.</summary>
        public Span<T> Slice(int start, int length)
        {
            SpanWindow.Check(start, length, _length);
            return new Span<T>(_items, _start + start, length);
        }

        /// <summary>Copies this span into a new array.</summary>
        public T[] ToArray()
        {
            T[] copy = new T[_length];
            for (int i = 0; i < _length; i++)
            {
                copy[i] = _items[_start + i];
            }
            return copy;
        }

        /// <summary>Copies this span into <paramref name="destination"/>. When the two overlap in
        /// the same array, every element arrives as it was before the copy began.</summary>
        public void CopyTo(Span<T> destination)
        {
            if (destination.Length < _length)
            {
                throw new ArgumentException();
            }
            destination.CopyFrom(_items, _start, _length);
        }

        /// <summary>Writes <paramref name="length"/> elements of <paramref name="source"/>, starting
        /// at <paramref name="sourceStart"/>, into the start of this span. When the source is this
        /// span's own array and begins before this span does, the elements are copied last to first,
        /// so none is overwritten before it has been read.</summary>
        internal void CopyFrom(T[] source, int sourceStart, int length)
        {
            if ((object)source == (object)_items && sourceStart < _start)
            {
                for (int i = length - 1; i >= 0; i--)
                {
                    _items[_start + i] = source[sourceStart + i];
                }
                return;
            }
            for (int i = 0; i < length; i++)
            {
                _items[_start + i] = source[sourceStart + i];
            }
        }

        /// <summary>Sets every element of this span to <paramref name="value"/>.</summary>
        public void Fill(T value)
        {
            for (int i = 0; i < _length; i++)
            {
                _items[_start + i] = value;
            }
        }

        /// <summary>Sets every element of this span to the default value of
        /// <typeparamref name="T"/>.</summary>
        public void Clear()
        {
            T zero = default(T);
            for (int i = 0; i < _length; i++)
            {
                _items[_start + i] = zero;
            }
        }
    }

    public readonly ref struct ReadOnlySpan<T>
    {
        private readonly T[] _items;
        private readonly int _start;
        private readonly int _length;

        /// <summary>Creates a read-only span over the whole of <paramref name="array"/>.</summary>
        public ReadOnlySpan(T[] array)
        {
            if (array == null)
            {
                _items = null;
                _start = 0;
                _length = 0;
                return;
            }
            _items = array;
            _start = 0;
            _length = array.Length;
        }

        /// <summary>Creates a read-only span over <paramref name="length"/> elements of
        /// <paramref name="array"/> beginning at <paramref name="start"/>.</summary>
        public ReadOnlySpan(T[] array, int start, int length)
        {
            if (array == null)
            {
                if (start != 0 || length != 0)
                {
                    throw new ArgumentOutOfRangeException();
                }
                _items = null;
                _start = 0;
                _length = 0;
                return;
            }
            SpanWindow.Check(start, length, array.Length);
            _items = array;
            _start = start;
            _length = length;
        }

        /// <summary>A read-only span over the whole of <paramref name="array"/>; a null array is
        /// an empty span.</summary>
        public static implicit operator ReadOnlySpan<T>(T[] array)
        {
            return new ReadOnlySpan<T>(array);
        }

        /// <summary>Tests whether two spans cover the same range of the same array.</summary>
        /// <param name="left">The first span.</param>
        /// <param name="right">The second span.</param>
        /// <returns>True if the starting locations and lengths match, including two default spans.</returns>
        public static bool operator ==(ReadOnlySpan<T> left, ReadOnlySpan<T> right)
        {
            return left._items == right._items && left._start == right._start && left._length == right._length;
        }

        /// <summary>Tests whether two spans differ in starting location or length.</summary>
        /// <param name="left">The first span.</param>
        /// <param name="right">The second span.</param>
        /// <returns>True if the spans have different backing arrays, offsets or lengths.</returns>
        public static bool operator !=(ReadOnlySpan<T> left, ReadOnlySpan<T> right)
        {
            return !(left == right);
        }

        /// <summary>The number of elements in this span.</summary>
        public int Length { get { return _length; } }

        /// <summary>Whether this span is empty.</summary>
        public bool IsEmpty { get { return _length == 0; } }

        /// <summary>The element at <paramref name="index"/>, by read-only reference.</summary>
        public ref readonly T this[int index]
        {
            get
            {
                if (index < 0 || index >= _length)
                {
                    throw new IndexOutOfRangeException();
                }
                return ref _items[_start + index];
            }
        }

        /// <summary>The rest of this span from <paramref name="start"/>.</summary>
        public ReadOnlySpan<T> Slice(int start)
        {
            if (start < 0 || start > _length)
            {
                throw new ArgumentOutOfRangeException();
            }
            return new ReadOnlySpan<T>(_items, _start + start, _length - start);
        }

        /// <summary><paramref name="length"/> elements of this span beginning at
        /// <paramref name="start"/>.</summary>
        public ReadOnlySpan<T> Slice(int start, int length)
        {
            SpanWindow.Check(start, length, _length);
            return new ReadOnlySpan<T>(_items, _start + start, length);
        }

        /// <summary>Copies this span into a new array.</summary>
        public T[] ToArray()
        {
            T[] copy = new T[_length];
            for (int i = 0; i < _length; i++)
            {
                copy[i] = _items[_start + i];
            }
            return copy;
        }

        /// <summary>Copies this span into <paramref name="destination"/>. When the two overlap in
        /// the same array, every element arrives as it was before the copy began.</summary>
        public void CopyTo(Span<T> destination)
        {
            if (destination.Length < _length)
            {
                throw new ArgumentException();
            }
            destination.CopyFrom(_items, _start, _length);
        }

        internal T[] BackingArray { get { return _items; } }
        internal int BackingStart { get { return _start; } }
    }
}
#endif
