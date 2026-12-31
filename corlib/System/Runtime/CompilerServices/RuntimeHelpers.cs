// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.RuntimeHelpers
namespace System.Runtime.CompilerServices
{
    /// <summary>Reserved for the compiler: services the runtime provides to generated code.</summary>
#if LAMELLA_SURFACE_NETFX_2_0
    public static class RuntimeHelpers
#else
    public sealed class RuntimeHelpers
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private RuntimeHelpers() { }
#endif

        /// <summary>The byte offset from a string reference to its first character (ECMA-335 6th ed
        /// IV.5.2).</summary>
        public static int OffsetToStringData
        {
            [Lamella.Runtime.RuntimeProvided] get { throw new NotSupportedException(); }
        }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Ensures the remaining stack is large enough for the average .NET function.</summary>
        /// <remarks>
        /// IMPORTANT: this runtime bounds the call stack by FRAME COUNT and raises a reported
        /// overflow at that bound, so this method always returns and never throws. Code that must
        /// react to a deep stack should handle the overflow rather than pre-check for it.
        /// </remarks>
        public static void EnsureSufficientExecutionStack()
        {
        }
#endif

#if LAMELLA_SURFACE_NETCORE_3_0
        /// <summary>The elements of <paramref name="array"/> that <paramref name="range"/> names, in an array of their own.
        /// The compiler calls it for <c>array[a..b]</c>.</summary>
        /// <exception cref="ArgumentNullException"><paramref name="array"/> is null.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="range"/> is not inside
        /// <paramref name="array"/>.</exception>
        public static T[] GetSubArray<T>(T[] array, Range range) { return (T[])GetSubArray((Array)array, range); }

        internal static Array GetSubArray(Array array, Range range)
        {
            if (array == null) throw new ArgumentNullException("array");
            int start, count;
            range.Measure(array.Length, out start, out count);
            return Array.CloneRange(array, start, count);
        }
#endif
    }
}
