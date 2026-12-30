#if LAMELLA_SURFACE_NETCORE_2_1
namespace System
{
    /// <summary>Provides array extensions for creating storable views.</summary>
    public static class MemoryExtensions
    {
        /// <summary>Returns a writable view of an entire array.</summary>
        /// <typeparam name="T">The type of each element.</typeparam>
        /// <param name="array">The array to share, or null for an empty view.</param>
        /// <exception cref="ArrayTypeMismatchException">The array requires a more specific reference type.</exception>
        public static Memory<T> AsMemory<T>(this T[] array)
        {
            return new Memory<T>(array);
        }

        /// <summary>Returns a writable view from an offset to the end of an array.</summary>
        /// <typeparam name="T">The type of each element.</typeparam>
        /// <param name="array">The array to share, or null for the empty view at offset zero.</param>
        /// <param name="start">The zero-based offset in the array.</param>
        /// <exception cref="ArrayTypeMismatchException">The array requires a more specific reference type.</exception>
        /// <exception cref="ArgumentOutOfRangeException">The offset is negative or exceeds the array length.</exception>
        public static Memory<T> AsMemory<T>(this T[] array, int start)
        {
            int length = array == null || start < 0 ? 0 : array.Length - start;
            return new Memory<T>(array, start, length);
        }

        /// <summary>Returns a writable view of a contiguous part of an array.</summary>
        /// <typeparam name="T">The type of each element.</typeparam>
        /// <param name="array">The array to share, or null for the empty view at offset zero.</param>
        /// <param name="start">The zero-based offset in the array.</param>
        /// <param name="length">The number of elements to include.</param>
        /// <exception cref="ArrayTypeMismatchException">The array requires a more specific reference type.</exception>
        /// <exception cref="ArgumentOutOfRangeException">The range lies outside the array.</exception>
        public static Memory<T> AsMemory<T>(this T[] array, int start, int length)
        {
            return new Memory<T>(array, start, length);
        }
    }
}
#endif
