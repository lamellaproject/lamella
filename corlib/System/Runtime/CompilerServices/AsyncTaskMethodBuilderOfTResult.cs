// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.AsyncTaskMethodBuilder<TResult>
#if LAMELLA_SURFACE_NETFX_4_5
namespace System.Runtime.CompilerServices
{
    /// <summary>Builds the task an <c>async</c> method returning
    /// <see cref="System.Threading.Tasks.Task{TResult}"/> hands back; compiler-generated code uses it.</summary>
    /// <typeparam name="TResult">The type of the method's value.</typeparam>
    public struct AsyncTaskMethodBuilder<TResult>
    {
        private System.Threading.Tasks.Task<TResult> _task;

        /// <summary>A builder with a pending task.</summary>
        /// <returns>The builder.</returns>
        public static AsyncTaskMethodBuilder<TResult> Create()
        {
            AsyncTaskMethodBuilder<TResult> builder = new AsyncTaskMethodBuilder<TResult>();
            builder._task = new System.Threading.Tasks.Task<TResult>();
            return builder;
        }

        /// <summary>The task the method returns, pending until the method finishes.</summary>
        public System.Threading.Tasks.Task<TResult> Task
        {
            get { return _task; }
        }

        /// <summary>Completes the task with <paramref name="result"/>.</summary>
        /// <param name="result">The method's value.</param>
        /// <exception cref="InvalidOperationException">The task has already finished.</exception>
        public void SetResult(TResult result)
        {
            _task.SetResult(result);
        }

        /// <summary>Completes the task with <paramref name="exception"/>.</summary>
        /// <param name="exception">The exception the method threw.</param>
        /// <exception cref="ArgumentNullException"><paramref name="exception"/> is null.</exception>
        /// <exception cref="InvalidOperationException">The task has already finished.</exception>
        public void SetException(Exception exception)
        {
            if (exception == null) throw new ArgumentNullException("exception");
            _task.SetException(exception);
        }

        /// <summary>Runs the state machine to its first suspension or to its end. Compiler-generated code calls it.</summary>
        /// <typeparam name="TStateMachine">The type of the state machine.</typeparam>
        /// <param name="stateMachine">The state machine of the method.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stateMachine"/> is null.</exception>
        public void Start<TStateMachine>(ref TStateMachine stateMachine) where TStateMachine : IAsyncStateMachine
        {
            AsyncMethodBuilderCore.Start<TStateMachine>(ref stateMachine);
        }

        /// <summary>Gives the builder the state machine that was put on the heap. This builder does not need it.</summary>
        /// <param name="stateMachine">The state machine of the method.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stateMachine"/> is null.</exception>
        public void SetStateMachine(IAsyncStateMachine stateMachine)
        {
            AsyncMethodBuilderCore.SetStateMachine(stateMachine);
        }

        /// <summary>Goes on with the state machine when <paramref name="awaiter"/> has finished.</summary>
        /// <typeparam name="TAwaiter">The type of the awaiter.</typeparam>
        /// <typeparam name="TStateMachine">The type of the state machine.</typeparam>
        /// <param name="awaiter">The awaiter of the operation that the method waits for.</param>
        /// <param name="stateMachine">The state machine of the method.</param>
        public void AwaitOnCompleted<TAwaiter, TStateMachine>(ref TAwaiter awaiter, ref TStateMachine stateMachine)
            where TAwaiter : INotifyCompletion
            where TStateMachine : IAsyncStateMachine
        {
            awaiter.OnCompleted(AsyncMethodBuilderCore.Continuation<TStateMachine>(ref stateMachine));
        }

        /// <summary>Goes on with the state machine when <paramref name="awaiter"/> has finished. The awaiter is told by
        /// <see cref="ICriticalNotifyCompletion.UnsafeOnCompleted"/>.</summary>
        /// <typeparam name="TAwaiter">The type of the awaiter.</typeparam>
        /// <typeparam name="TStateMachine">The type of the state machine.</typeparam>
        /// <param name="awaiter">The awaiter of the operation that the method waits for.</param>
        /// <param name="stateMachine">The state machine of the method.</param>
        public void AwaitUnsafeOnCompleted<TAwaiter, TStateMachine>(ref TAwaiter awaiter, ref TStateMachine stateMachine)
            where TAwaiter : ICriticalNotifyCompletion
            where TStateMachine : IAsyncStateMachine
        {
            awaiter.UnsafeOnCompleted(AsyncMethodBuilderCore.Continuation<TStateMachine>(ref stateMachine));
        }
    }
}
#endif
