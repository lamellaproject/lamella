#if LAMELLA_SURFACE_WAIT_HANDLES
namespace Lamella.Runtime
{
    internal sealed class WaitHandleErrors
    {
        private WaitHandleErrors() { }

        // Callers can inspect the parameter or object name on these exceptions (ECMA-335 6th ed
        // IV.5.3: ArgumentException.ParamName, ObjectDisposedException.ObjectName).
        internal static void Throw(System.Exception error)
        {
            throw error;
        }
    }
}
#endif
