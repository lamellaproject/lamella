#if LAMELLA_SURFACE_NETFX_4_0
namespace System.Threading.Tasks
{
    // Only the second and subsequent callbacks need links. A circular
    // list needs just its tail to append in registration order.
    internal sealed class TaskContinuation
    {
        private readonly Action _callback;
        private TaskContinuation _next;

        internal TaskContinuation(Action callback, TaskContinuation tail)
        {
            _callback = callback;
            _next = tail == null ? this : tail._next;
            if (tail != null) tail._next = this;
        }

        internal static Action Take(ref TaskContinuation tail)
        {
            TaskContinuation first = tail._next;
            if (first == tail) tail = null;
            else tail._next = first._next;
            return first._callback;
        }
    }
}
#endif
