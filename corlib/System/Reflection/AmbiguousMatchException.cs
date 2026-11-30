// Lamella managed corlib (from scratch). -- System.Reflection.AmbiguousMatchException
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public sealed class AmbiguousMatchException : SystemException
    {
        public AmbiguousMatchException() : base("Ambiguous match found.") { }
        public AmbiguousMatchException(string message) : base(message) { }
        public AmbiguousMatchException(string message, Exception inner) : base(message, inner) { }
    }
}
#endif
