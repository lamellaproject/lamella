// Lamella managed corlib (from scratch). -- System.Threading.Tasks.TaskCompletionSource<TResult>
#if LAMELLA_SURFACE_NETFX_4_0
namespace System.Threading.Tasks
{
    /// <summary>Produces a <see cref="System.Threading.Tasks.Task{TResult}"/> that code settles
    /// later.</summary>
    /// <typeparam name="TResult">The type of the task's value.</typeparam>
    public class TaskCompletionSource<TResult>
    {
        private readonly System.Threading.Tasks.Task<TResult> _task;

        /// <summary>A source with a pending task.</summary>
        public TaskCompletionSource()
        {
            _task = new System.Threading.Tasks.Task<TResult>();
        }

        /// <summary>The task this source settles.</summary>
        public System.Threading.Tasks.Task<TResult> Task
        {
            get { return _task; }
        }

        /// <summary>Completes the task with <paramref name="result"/>.</summary>
        /// <param name="result">The value.</param>
        /// <exception cref="InvalidOperationException">The task has already finished.</exception>
        public void SetResult(TResult result)
        {
            if (!_task.TryPublishResult(result)) System.Threading.Tasks.Task.RefuseSecondResult();
            System.Threading.Tasks.Task.Dispatch(_task, System.Threading.Tasks.Task.Nested);
        }

        /// <summary>Completes the task with <paramref name="result"/>, unless it has already
        /// finished.</summary>
        /// <param name="result">The value.</param>
        /// <returns>True when this call completed the task.</returns>
        public bool TrySetResult(TResult result)
        {
            if (!_task.TryPublishResult(result)) return false;
            System.Threading.Tasks.Task.Dispatch(_task, System.Threading.Tasks.Task.Nested);
            return true;
        }

        /// <summary>Completes the task with <paramref name="exception"/>.</summary>
        /// <param name="exception">The exception.</param>
        /// <exception cref="ArgumentNullException"><paramref name="exception"/> is null.</exception>
        /// <exception cref="InvalidOperationException">The task has already finished.</exception>
        public void SetException(Exception exception)
        {
            if (!TrySetException(exception)) System.Threading.Tasks.Task.RefuseSecondResult();
        }

        /// <summary>Completes the task with <paramref name="exception"/>, unless it has already
        /// finished.</summary>
        /// <param name="exception">The exception.</param>
        /// <returns>True when this call completed the task.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="exception"/> is null.</exception>
        public bool TrySetException(Exception exception)
        {
            return _task.TrySetException(exception);
        }
    }
}
#endif
