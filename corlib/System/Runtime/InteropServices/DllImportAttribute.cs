// Lamella managed corlib (from scratch). -- System.Runtime.InteropServices.DllImportAttribute
namespace System.Runtime.InteropServices
{
    /// <summary>Says that a method is a function of a library outside managed code, and names that library.</summary>
    [AttributeUsage(AttributeTargets.Method, Inherited = false)]
    public sealed class DllImportAttribute : Attribute
    {
        private readonly string _value;

        /// <summary>The function's name in the library, or null for the method's own name.</summary>
        public string EntryPoint;

        /// <summary>The form that text takes when it is passed to the function.</summary>
        public CharSet CharSet;

        /// <summary>Whether the error that the function leaves with the operating system is kept for the caller.</summary>
        public bool SetLastError;

        /// <summary>Whether the library is searched for the function's name exactly as it is written, and for no variant of it.</summary>
        public bool ExactSpelling;

        /// <summary>How the function takes its arguments. A declaration that does not say so calls the function as the platform's
        /// own functions are called.</summary>
        public CallingConvention CallingConvention;

#if LAMELLA_SURFACE_NETFX_1_1
        /// <summary>Whether a character that the function's character set lacks may be passed as a similar one.</summary>
        public bool BestFitMapping;
#endif

        /// <summary>Whether the method's signature is the function's own. A declaration that does not say so keeps it. Where it is
        /// false, the function returns a status, and a status of failure becomes an exception.</summary>
        public bool PreserveSig;

#if LAMELLA_SURFACE_NETFX_1_1
        /// <summary>Whether a character that the function's character set lacks is an error, and not passed as a question mark.</summary>
        public bool ThrowOnUnmappableChar;
#endif

        /// <summary>A function of the library <paramref name="dllName"/>.</summary>
        public DllImportAttribute(string dllName) { _value = dllName; }

        /// <summary>The library that holds the function.</summary>
        public string Value { get { return _value; } }
    }
}
