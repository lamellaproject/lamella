// Lamella managed corlib (from scratch). -- System.Array
namespace System
{
    public abstract class Array : ICloneable, System.Collections.ICollection, System.Collections.IEnumerable, System.Collections.IList
    {
        internal Array() { }

        public int Length { [Lamella.Runtime.RuntimeProvided] get { return 0; } }
        public int Rank { [Lamella.Runtime.RuntimeProvided] get { return 0; } }
        [Lamella.Runtime.RuntimeProvided] public int GetLength(int dimension) { return 0; }

        public int GetLowerBound(int dimension)
        {
            GetLength(dimension);
            return 0;
        }

        public int GetUpperBound(int dimension)
        {
            return GetLength(dimension) - 1;
        }

        public bool IsFixedSize { get { return true; } }
        public bool IsReadOnly { get { return false; } }
        public bool IsSynchronized { get { return false; } }
        public object SyncRoot { get { return this; } }

        // ICollection's count is the array's length, implemented explicitly as .NET implements it:
        // `Length` is the member a caller holding the array names.
        int System.Collections.ICollection.Count { get { return Length; } }

        // IList's members, implemented explicitly as .NET implements them. An array is a list of
        // fixed size: the indexer reads and writes an element as GetValue and SetValue do, IndexOf
        // and Contains search as Array.IndexOf does, and Clear sets every element to its default;
        // Add, Insert, Remove and RemoveAt throw NotSupportedException, because an array's length
        // cannot change. A multi-dimensional array is a list too: its indexer throws
        // ArgumentException and its searches throw RankException, as GetValue and IndexOf do.
        object System.Collections.IList.this[int index]
        {
            get { return GetValue(index); }
            set { SetValue(value, index); }
        }

        int System.Collections.IList.Add(object value)
        {
            throw new NotSupportedException("Collection was of a fixed size.");
        }

        bool System.Collections.IList.Contains(object value)
        {
            return IndexOf(this, value) >= GetLowerBound(0);
        }

        void System.Collections.IList.Clear()
        {
            Clear(this, 0, Length);
        }

        int System.Collections.IList.IndexOf(object value)
        {
            return IndexOf(this, value);
        }

        void System.Collections.IList.Insert(int index, object value)
        {
            throw new NotSupportedException("Collection was of a fixed size.");
        }

        void System.Collections.IList.Remove(object value)
        {
            throw new NotSupportedException("Collection was of a fixed size.");
        }

        void System.Collections.IList.RemoveAt(int index)
        {
            throw new NotSupportedException("Collection was of a fixed size.");
        }

        public object GetValue(int index)
        {
            Lamella.Runtime.ArrayAccess.CheckSingleIndex(this, index);
            return Lamella.Runtime.ArrayAccess.GetFlatValue(this, index);
        }

        public void SetValue(object value, int index)
        {
            Lamella.Runtime.ArrayAccess.CheckSingleIndex(this, index);
            if (!Lamella.Runtime.ArrayAccess.StoreConverted(this, value, index))
                Lamella.Runtime.ArrayAccess.SetFlatValue(this, value, index);
        }

        // SetValue for a value that needs no conversion to the element type, such as one that came out of an array of that
        // type. A compiled program that calls no more than this does not carry the code that converts.
        internal void SetAsStored(object value, int index)
        {
            Lamella.Runtime.ArrayAccess.CheckSingleIndex(this, index);
            Lamella.Runtime.ArrayAccess.SetFlatValue(this, value, index);
        }

        public System.Collections.IEnumerator GetEnumerator()
        {
            return new ArrayEnumerator(this);
        }

        // A shallow copy has the same element type and shares its reference elements (ECMA-335
        // 6th ed IV.5.3, the BCL's System.Array.Clone).
        [Lamella.Runtime.RuntimeProvided] public object Clone() { return null; }

        [Lamella.Runtime.RuntimeProvided] internal static Array CloneRange(Array array, int index, int length) { return null; }

        public static int IndexOf(Array array, object value)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            // An array of more than one dimension is refused before the search, as in every overload.
            if (array.Rank != 1) throw new RankException("Only single dimension arrays are supported here.");
            int n = array.Length;
            for (int i = 0; i < n; i++)
            {
                object element = array.GetValue(i);
                if (value == null)
                {
                    if (element == null) return i;
                }
                else if (element != null && element.Equals(value))
                {
                    return i;
                }
            }
            return -1;
        }

        public static int IndexOf(Array array, object value, int startIndex)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            return IndexOf(array, value, startIndex, array.Length - startIndex);
        }

        public static int IndexOf(Array array, object value, int startIndex, int count)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            if (array.Rank != 1) throw new RankException("Only single dimension arrays are supported here.");
            int n = array.Length;
            if (startIndex < 0 || startIndex > n) throw new ArgumentOutOfRangeException("startIndex");
            if (count < 0 || startIndex > n - count) throw new ArgumentOutOfRangeException("count");
            int end = startIndex + count;
            for (int i = startIndex; i < end; i++)
            {
                object element = array.GetValue(i);
                if (value == null) { if (element == null) return i; }
                else if (element != null && element.Equals(value)) return i;
            }
            return -1;
        }

        public static int LastIndexOf(Array array, object value)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            return LastIndexOf(array, value, array.Length - 1);
        }

        public static int LastIndexOf(Array array, object value, int startIndex)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            int n = array.Length;
            if (n == 0) return -1;
            if (startIndex < 0 || startIndex >= n) throw new ArgumentOutOfRangeException("startIndex");
            // An array of more than one dimension is refused after the range checks, in .NET's order,
            // so the search of an empty one returns -1.
            if (array.Rank != 1) throw new RankException("Only single dimension arrays are supported here.");
            for (int i = startIndex; i >= 0; i--)
            {
                object element = array.GetValue(i);
                if (value == null) { if (element == null) return i; }
                else if (element != null && element.Equals(value)) return i;
            }
            return -1;
        }

        public static void Reverse(Array array)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            Reverse(array, 0, array.Length);
        }

        public static void Reverse(Array array, int index, int length)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            if (index < 0) throw new ArgumentOutOfRangeException("index");
            if (length < 0) throw new ArgumentOutOfRangeException("length");
            if (array.Length - index < length) throw new ArgumentException("array");
            // An array of more than one dimension is refused after the range checks, in .NET's order.
            if (array.Rank != 1) throw new RankException("Only single dimension arrays are supported here.");
            int i = index;
            int j = index + length - 1;
            while (i < j)
            {
                object tmp = array.GetValue(i);
                array.SetAsStored(array.GetValue(j), i);
                array.SetAsStored(tmp, j);
                i = i + 1;
                j = j - 1;
            }
        }

        public void Initialize()
        {
        }

        public static void Copy(Array sourceArray, Array destinationArray, int length)
        {
            Copy(sourceArray, 0, destinationArray, 0, length);
        }

        internal static void CopyAsStored(Array sourceArray, Array destinationArray, int length)
        {
            CopyAsStored(sourceArray, 0, destinationArray, 0, length);
        }

        public static void Copy(Array sourceArray, int sourceIndex, Array destinationArray, int destinationIndex, int length)
        {
            if (!CopyConverted(sourceArray, sourceIndex, destinationArray, destinationIndex, length))
                CopyAsStored(sourceArray, sourceIndex, destinationArray, destinationIndex, length);
        }

        // The part of Copy that converts: it widens each number, or takes each value out of its box, and refuses a pair of
        // arrays that cannot be copied. It answers false for every other copy, and for arguments that CopyAsStored has an
        // exception for. This body is the interpreter's, which does all of it in CopyCore. A compiled class library has the
        // body that converts in its place.
        private static bool CopyConverted(Array source, int sourceIndex, Array destination, int destinationIndex, int length) { return false; }

        // This is Copy for two arrays between which no element is converted, such as two of one type. The class library calls it
        // wherever it copies its own elements, so that a compiled program does not carry the code that converts.
        internal static void CopyAsStored(Array sourceArray, int sourceIndex, Array destinationArray, int destinationIndex, int length)
        {
            if ((object)sourceArray == null) throw new ArgumentNullException("sourceArray");
            if ((object)destinationArray == null) throw new ArgumentNullException("destinationArray");
            if (sourceArray.Rank != destinationArray.Rank) throw new RankException("The specified arrays must have the same number of dimensions.");
            if (length < 0)
            {
                string text = Int32.Decimal(length);
                throw new ArgumentOutOfRangeException("length", text, "length ('" + text + "') must be a non-negative value.");
            }
            if (sourceIndex < 0)
            {
                string text = Int32.Decimal(sourceIndex);
                throw new ArgumentOutOfRangeException("sourceIndex", text, "sourceIndex ('" + text + "') must be greater than or equal to '0'.");
            }
            if (destinationIndex < 0)
            {
                string text = Int32.Decimal(destinationIndex);
                throw new ArgumentOutOfRangeException("destinationIndex", text, "destinationIndex ('" + text + "') must be greater than or equal to '0'.");
            }
            if (sourceIndex > sourceArray.Length - length) throw new ArgumentException("Source array was not long enough. Check the source index, length, and the array's lower bounds.", "sourceArray");
            if (destinationIndex > destinationArray.Length - length) throw new ArgumentException("Destination array was not long enough. Check the destination index, length, and the array's lower bounds.", "destinationArray");
            if (CopyCore(sourceArray, sourceIndex, destinationArray, destinationIndex, length)) return;
            bool backward = (object)sourceArray == (object)destinationArray && destinationIndex > sourceIndex;
            if (backward)
            {
                for (int i = length - 1; i >= 0; i--)
                    Lamella.Runtime.ArrayAccess.SetFlatValue(destinationArray,
                        Lamella.Runtime.ArrayAccess.GetFlatValue(sourceArray, sourceIndex + i), destinationIndex + i);
            }
            else
            {
                for (int i = 0; i < length; i++)
                    Lamella.Runtime.ArrayAccess.SetFlatValue(destinationArray,
                        Lamella.Runtime.ArrayAccess.GetFlatValue(sourceArray, sourceIndex + i), destinationIndex + i);
            }
        }

        public void CopyTo(Array array, int index)
        {
            if ((object)array != null && array.Rank != 1) throw new ArgumentException("array");
            Copy(this, GetLowerBound(0), array, index, Length);
        }

        internal void CopyToAsStored(Array array, int index)
        {
            if ((object)array != null && array.Rank != 1) throw new ArgumentException("array");
            CopyAsStored(this, GetLowerBound(0), array, index, Length);
        }

        [Lamella.Runtime.RuntimeProvided]
        private static bool CopyCore(Array source, int sourceIndex, Array destination, int destinationIndex, int length) { return false; }

        public static void Clear(Array array, int index, int length)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            if (index < 0 || length < 0 || index > array.Length - length)
            {
                throw new IndexOutOfRangeException();
            }
            ClearCore(array, index, length);
        }

        [Lamella.Runtime.RuntimeProvided] private static void ClearCore(Array array, int index, int length) { }

        public static Array CreateInstance(Type elementType, int length)
        {
            if ((object)elementType == null) throw new ArgumentNullException("elementType");
            if (length < 0) throw new ArgumentOutOfRangeException("length");
#if LAMELLA_SURFACE_NETFX_2_0
            if (elementType.ContainsGenericParameters) throw new NotSupportedException("Cannot create arrays of open type.");
#endif
            return CreateInstanceCore(elementType, length);
        }

        [Lamella.Runtime.RuntimeProvided] private static Array CreateInstanceCore(Type elementType, int length) { return null; }

        public static void Sort(Array array)
        {
            if ((object)array == null) throw new ArgumentNullException("array");
            if (array.Rank != 1) throw new RankException("Only single dimension arrays are supported here.");
            try
            {
                InsertionSort(array);
            }
            catch (ArgumentException e)
            {
                throw new InvalidOperationException("Failed to compare two elements in the array.", new ArgumentException(e.Message));
            }
            catch (Exception)
            {
                throw new InvalidOperationException("Failed to compare two elements in the array.");
            }
        }

        private static void InsertionSort(Array array)
        {
            System.Collections.IComparer comparer = System.Collections.Comparer.Default;
            int n = array.Length;
            for (int i = 1; i < n; i++)
            {
                object key = array.GetValue(i);
                int j = i - 1;
                while (j >= 0 && comparer.Compare(key, array.GetValue(j)) < 0)
                {
                    array.SetAsStored(array.GetValue(j), j + 1);
                    j = j - 1;
                }
                array.SetAsStored(key, j + 1);
            }
        }

        public static int BinarySearch(Array array, object value)
        {
            return BinarySearch(array, value, System.Collections.Comparer.Default);
        }

        public static int BinarySearch(Array array, object value, System.Collections.IComparer comparer)
        {
            if (array == null) throw new ArgumentNullException("array");
            return BinarySearch(array, 0, array.Length, value, comparer);
        }

        public static int BinarySearch(Array array, int index, int length, object value, System.Collections.IComparer comparer)
        {
            if (array == null) throw new ArgumentNullException("array");
            if (index < 0) throw new ArgumentOutOfRangeException("index");
            if (length < 0) throw new ArgumentOutOfRangeException("length");
            if (index > array.Length - length) throw new ArgumentException("array");
            // An array of more than one dimension is refused after the range checks, in .NET's order.
            if (array.Rank != 1) throw new RankException("Only single dimension arrays are supported here.");
            if (comparer == null) comparer = System.Collections.Comparer.Default;
            int lo = index;
            int hi = index + length - 1;
            while (lo <= hi)
            {
                int mid = lo + ((hi - lo) >> 1);
                int order = comparer.Compare(array.GetValue(mid), value);
                if (order == 0) return mid;
                if (order < 0) lo = mid + 1;
                else hi = mid - 1;
            }
            return ~lo;
        }
    }

    // The rightmost dimension varies fastest in a row-major traversal (ECMA-335 6th ed I.8.9.1).
    internal sealed class ArrayEnumerator : System.Collections.IEnumerator
    {
        private readonly Array array;
        private int index;

        internal ArrayEnumerator(Array array)
        {
            this.array = array;
            this.index = -1;
        }

        public bool MoveNext()
        {
            int length = array.Length;
            if (index < length) index++;
            return index < length;
        }

        public object Current
        {
            get
            {
                if (index < 0) throw new InvalidOperationException("Enumeration has not started. Call MoveNext.");
                if (index >= array.Length) throw new InvalidOperationException("Enumeration already finished.");
                return Lamella.Runtime.ArrayAccess.GetFlatValue(array, index);
            }
        }

        public void Reset()
        {
            index = -1;
        }
    }
}
