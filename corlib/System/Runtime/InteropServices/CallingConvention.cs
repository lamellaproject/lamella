// Lamella managed corlib (from scratch). -- System.Runtime.InteropServices.CallingConvention
namespace System.Runtime.InteropServices
{
    /// <summary>How a function outside managed code takes its arguments, and who removes them from the stack.</summary>
    public enum CallingConvention
    {
        /// <summary>The convention of the platform's own functions.</summary>
        Winapi = 1,

        /// <summary>The caller removes the arguments, so a function may take any number of them.</summary>
        Cdecl = 2,

        /// <summary>The function removes the arguments.</summary>
        StdCall = 3,

        /// <summary>The first argument is the object that the function belongs to, and is passed in a register.</summary>
        ThisCall = 4,

        /// <summary>The first arguments are passed in registers. No call out of managed code can use this convention.</summary>
        FastCall = 5
    }
}
