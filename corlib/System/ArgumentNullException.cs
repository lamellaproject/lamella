// Lamella managed corlib (from scratch). -- System.ArgumentNullException
namespace System
{
    public class ArgumentNullException : ArgumentException
    {
        public ArgumentNullException() : base("Value cannot be null.") { }
        public ArgumentNullException(string paramName) : base("Value cannot be null.", paramName) { }
#if LAMELLA_SURFACE_NETFX_2_0
        public ArgumentNullException(string message, Exception innerException) : base(message, innerException) { }
#endif
        public ArgumentNullException(string paramName, string message) : base(message, paramName) { }
    }
}
