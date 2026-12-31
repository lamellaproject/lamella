#if LAMELLA_SURFACE_WAIT_HANDLES
namespace System
{
    public class DuplicateWaitObjectException : ArgumentException
    {
        private const string DefaultMessage = "Duplicate objects in argument.";

        public DuplicateWaitObjectException() : base(DefaultMessage) { }
        public DuplicateWaitObjectException(string parameterName) : base(DefaultMessage, parameterName) { }
        public DuplicateWaitObjectException(string parameterName, string message) : base(message, parameterName) { }
#if LAMELLA_SURFACE_NETFX_2_0
        public DuplicateWaitObjectException(string message, Exception innerException) : base(message, innerException) { }
#endif
    }
}
#endif
