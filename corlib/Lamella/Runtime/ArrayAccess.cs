namespace Lamella.Runtime
{
    internal sealed class ArrayAccess
    {
        private ArrayAccess() { }

        internal static void CheckSingleIndex(System.Array array, int index)
        {
            if (array.Rank != 1) throw new System.ArgumentException("Array was not a one-dimensional array.");
            if ((uint)index >= (uint)array.Length) throw new System.IndexOutOfRangeException();
        }

        // The enumerator and range operations index the array in row-major order, the order in
        // which its elements are laid out (ECMA-335 6th ed I.8.9.1).
        [RuntimeProvided]
        internal static object GetFlatValue(System.Array array, int index) { return null; }

        [RuntimeProvided]
        internal static void SetFlatValue(System.Array array, object value, int index) { }

#if LAMELLA_SURFACE_NETCORE_2_1
        // The element type of a vector is recorded when the array is created,
        // including when it has no first element to inspect.
        [RuntimeProvided]
        internal static System.Type ElementType(System.Array array)
        {
            return array.GetType().GetElementType();
        }

        // An empty reference array has no element whose address can be checked for writing.
        [RuntimeProvided]
        internal static bool CanWriteAs(System.Array array, System.Type elementType)
        {
            return array.GetType().GetElementType() == elementType;
        }
#endif

        // Array.SetValue for a number that has to be widened to the element type of a one-dimensional array. It answers false
        // for every other value, which SetFlatValue stores or refuses. This body is the interpreter's, whose SetFlatValue
        // widens too. A compiled class library has the body that widens in its place, as for Array.CopyConverted.
        internal static bool StoreConverted(System.Array array, object value, int index) { return false; }
    }
}
