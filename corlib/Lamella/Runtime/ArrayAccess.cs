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
    }
}
