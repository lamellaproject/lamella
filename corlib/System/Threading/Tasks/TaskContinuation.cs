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

        // Takes the first callback of a task that has several, and once that is
        // gone the oldest of the others. A full heap may refuse a call that
        // goes deeper than those before it, so all of them come out this way.
        internal static Action Take(ref Action first, ref TaskContinuation tail)
        {
            Action callback = first;
            if (callback != null)
            {
                first = null;
                return callback;
            }
            TaskContinuation oldest = tail._next;
            if (oldest == tail) tail = null;
            else tail._next = oldest._next;
            return oldest._callback;
        }
    }
}
#endif
