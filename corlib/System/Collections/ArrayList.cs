// Lamella managed corlib (from scratch). -- System.Collections.ArrayList
namespace System.Collections
{
    // Every public instance member is virtual, as ECMA-335's library (TR/84, 1st edition) and .NET declare
    // them, so a subclass overrides any of them and its override is the one an ArrayList or IList
    // reference calls.
    public class ArrayList : IList, ICloneable
    {
        private object[] items;
        private int size;

        internal int version;

        private const int DefaultCapacity = 4;

        public ArrayList() { items = new object[0]; size = 0; }

        public ArrayList(int capacity)
        {
            if (capacity < 0) throw new ArgumentOutOfRangeException("capacity");
            items = new object[capacity];
            size = 0;
        }


        // A full list grows by setting its own Capacity, which is virtual, so a subclass that overrides
        // Capacity's setter is called at every growth, as .NET calls it. An empty list grows to the
        // default capacity, and any other list to twice its capacity.
        private void Grow()
        {
            Capacity = items.Length == 0 ? DefaultCapacity : items.Length * 2;
        }

        public virtual int Count { get { return size; } }

        public virtual int Capacity
        {
            get { return items.Length; }
            set
            {
                if (value < size) throw new ArgumentOutOfRangeException("value");
                if (value == items.Length) return;
                object[] resized = new object[value > 0 ? value : DefaultCapacity];
                for (int i = 0; i < size; i++) resized[i] = items[i];
                items = resized;
            }
        }

        public virtual bool IsFixedSize { get { return false; } }
        public virtual bool IsReadOnly { get { return false; } }

        public virtual bool IsSynchronized { get { return false; } }

        public virtual object SyncRoot { get { return this; } }

        public virtual IEnumerator GetEnumerator() { return new ArrayListEnumerator(this); }

        public virtual object this[int index]
        {
            get
            {
                if (index < 0 || index >= size) throw new ArgumentOutOfRangeException("index");
                return items[index];
            }
            set
            {
                if (index < 0 || index >= size) throw new ArgumentOutOfRangeException("index");
                items[index] = value;
                version = version + 1;
            }
        }

        public virtual int Add(object value)
        {
            if (size == items.Length) Grow();
            items[size] = value;
            size = size + 1;
            version = version + 1;
            return size - 1;
        }

        public virtual int IndexOf(object value)
        {
            for (int i = 0; i < size; i++)
            {
                object element = items[i];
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

        public virtual int IndexOf(object value, int startIndex)
        {
            if (startIndex < 0 || startIndex > size) throw new ArgumentOutOfRangeException("startIndex");
            return IndexOf(value, startIndex, size - startIndex);
        }

        public virtual int IndexOf(object value, int startIndex, int count)
        {
            if (startIndex < 0 || startIndex > size) throw new ArgumentOutOfRangeException("startIndex");
            if (count < 0 || startIndex > size - count) throw new ArgumentOutOfRangeException("count");
            int end = startIndex + count;
            for (int i = startIndex; i < end; i++)
            {
                object element = items[i];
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

        public virtual bool Contains(object value) { return IndexOf(value) >= 0; }

        public virtual int BinarySearch(object value, IComparer comparer)
        {
            if (comparer == null) comparer = Comparer.Default;
            int lo = 0;
            int hi = size - 1;
            while (lo <= hi)
            {
                int mid = lo + ((hi - lo) >> 1);
                int order = comparer.Compare(items[mid], value);
                if (order == 0) return mid;
                if (order < 0) lo = mid + 1;
                else hi = mid - 1;
            }
            return ~lo;
        }

        public virtual void Insert(int index, object value)
        {
            if (index < 0 || index > size) throw new ArgumentOutOfRangeException("index");
            if (size == items.Length) Grow();
            for (int i = size; i > index; i--) items[i] = items[i - 1];
            items[index] = value;
            size = size + 1;
            version = version + 1;
        }

        public virtual void RemoveAt(int index)
        {
            if (index < 0 || index >= size) throw new ArgumentOutOfRangeException("index");
            for (int i = index; i < size - 1; i++) items[i] = items[i + 1];
            size = size - 1;
            items[size] = null;
            version = version + 1;
        }

        public virtual void Remove(object value)
        {
            int i = IndexOf(value);
            if (i >= 0) RemoveAt(i);
        }

        public virtual void Clear()
        {
            for (int i = 0; i < size; i++) items[i] = null;
            size = 0;
            version = version + 1;
        }

        public virtual void CopyTo(System.Array array, int index)
        {
            if ((object)array != null && array.Rank != 1) throw new ArgumentException("array");
            System.Array.Copy(items, 0, array, index, size);
        }

        public virtual void CopyTo(System.Array array) { CopyTo(array, 0); }

        public virtual object Clone()
        {
            ArrayList copy = new ArrayList();
            copy.Capacity = size > 0 ? size : DefaultCapacity;
            for (int i = 0; i < size; i++) copy.Add(items[i]);
            return copy;
        }

        public virtual object[] ToArray()
        {
            object[] result = new object[size];
            for (int i = 0; i < size; i++) result[i] = items[i];
            return result;
        }

        public virtual System.Array ToArray(Type type)
        {
            if ((object)type == null) throw new ArgumentNullException("type");
            System.Array result = System.Array.CreateInstance(type, size);
            for (int i = 0; i < size; i++) result.SetValue(items[i], i);
            return result;
        }
    }
}
