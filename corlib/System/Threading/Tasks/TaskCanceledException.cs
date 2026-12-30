#if LAMELLA_SURFACE_NETFX_4_0
namespace System.Threading.Tasks
{
    /// <summary>Identifies a canceled task.</summary>
    public class TaskCanceledException : OperationCanceledException
    {
        private readonly Task _task;

        /// <summary>Creates an exception with the task's cancellation token.</summary>
        /// <param name="task">The canceled task, if known.</param>
        public TaskCanceledException(Task task)
            : base("A task was canceled.", task == null ? CancellationToken.None : task.CancellationToken)
        {
            _task = task;
        }

        /// <summary>The canceled task, if known.</summary>
        public Task Task { get { return _task; } }
    }
}
#endif
