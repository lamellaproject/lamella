#if LAMELLA_SURFACE_RUNTIME_ASYNC && LAMELLA_SURFACE_NETFX_4_5
using System.Threading.Tasks;

namespace System.Runtime.CompilerServices
{
    /// <summary>Suspension points for methods with the async implementation flag
    /// (runtime async draft I.8.4.5).</summary>
    public static class AsyncHelpers
    {
        /// <summary>Resumes when the task finishes and propagates its exception.</summary>
        public static void Await(Task task)
        {
            if (!task.IsCompleted)
            {
                AsyncWait wait = new AsyncWait();
                task.AddContinuation(wait.Signal);
                wait.Suspend(ref wait.Signaled);
            }
            task.ThrowIfFaulted();
        }

        /// <summary>Resumes with the task's result or propagates its exception.</summary>
        public static T Await<T>(Task<T> task)
        {
            if (!task.IsCompleted)
            {
                AsyncWait wait = new AsyncWait();
                task.AddContinuation(wait.Signal);
                wait.Suspend(ref wait.Signaled);
            }
            task.ThrowIfFaulted();
            return task.ResultOnSuccess;
        }

        /// <summary>Registers a continuation with the awaiter. The caller reads the result.</summary>
        public static void AwaitAwaiter<TAwaiter>(TAwaiter awaiter) where TAwaiter : INotifyCompletion
        {
            AsyncWait wait = new AsyncWait();
            awaiter.OnCompleted(wait.Signal);
            wait.Suspend(ref wait.Signaled);
        }

        /// <summary>Registers through the critical notification interface.</summary>
        public static void UnsafeAwaitAwaiter<TAwaiter>(TAwaiter awaiter) where TAwaiter : ICriticalNotifyCompletion
        {
            AsyncWait wait = new AsyncWait();
            awaiter.UnsafeOnCompleted(wait.Signal);
            wait.Suspend(ref wait.Signaled);
        }
    }

    // Each registration gets its own identity, including two visits to the
    // same call in a loop. A callback can run inside registration. Passing
    // the flag by address lets the interpreter read it and detach the call
    // in one instruction (runtime async draft I.8.4.5).
    internal sealed class AsyncWait
    {
        internal bool Signaled;

        internal void Signal()
        {
            Signaled = true;
            Resume();
        }

        [Lamella.Runtime.RuntimeProvided]
        internal void Suspend(ref bool signaled) { }

        // A resumption ultimately returns the outer task to this callback.
        // The original caller already has that task.
        [Lamella.Runtime.RuntimeProvided]
        private Task Resume() { return null; }
    }
}
#endif
