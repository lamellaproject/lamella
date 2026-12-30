// Lamella managed corlib (from scratch). -- System.Threading.Tasks.Task<TResult>
#if LAMELLA_SURFACE_NETFX_4_0
namespace System.Threading.Tasks
{
    /// <summary>An operation that produces a value of type <typeparamref name="TResult"/> when it
    /// finishes.</summary>
    /// <typeparam name="TResult">The type of the value.</typeparam>
    public class Task<TResult> : Task
    {
        private TResult _result;

        internal Task() { }

        /// <summary>Waits for the operation to finish and returns its value.</summary>
        /// <exception cref="AggregateException">The operation faulted or was canceled.</exception>
        public TResult Result
        {
            get
            {
                if (!IsCompleted) ParkUntilSettled();
                ThrowIfFaultedAggregate();
                return _result;
            }
        }

#if LAMELLA_SURFACE_NETFX_4_5
        /// <summary>The awaiter an <c>await</c> of this task uses.</summary>
        /// <returns>The awaiter.</returns>
        public new System.Runtime.CompilerServices.TaskAwaiter<TResult> GetAwaiter()
        {
            return new System.Runtime.CompilerServices.TaskAwaiter<TResult>(this);
        }
#endif

        internal TResult ResultOnSuccess
        {
            get { return _result; }
        }

        internal void SetResult(TResult result)
        {
            if (!TryPublishResult(result)) RefuseSecondResult();
            Dispatch(this, Nested);
        }

        // A losing producer must leave the winning value untouched.
        // Publish the typed payload under the same lock as the state
        // (ECMA-335 I.12.6.5 and I.12.6.7). The caller dispatches.
        internal bool TryPublishResult(TResult result)
        {
#if LAMELLA_SURFACE_THREADS
            lock (this)
#endif
            {
                if (IsCompleted) return false;
                _result = result;
                PublishLocked(Succeeded, null);
            }
            return true;
        }
    }
}
#endif
