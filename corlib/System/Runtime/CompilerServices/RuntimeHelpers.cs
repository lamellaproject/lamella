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

        /// <summary>Ensures the remaining stack is large enough for the average .NET function.</summary>
        /// <remarks>
        /// IMPORTANT: this runtime bounds the call stack by FRAME COUNT and raises a reported
        /// overflow at that bound, so this method always returns and never throws. Code that must
        /// react to a deep stack should handle the overflow rather than pre-check for it.
        /// </remarks>
        public static void EnsureSufficientExecutionStack()
        {
        }
    }
}
