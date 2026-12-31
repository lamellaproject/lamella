// Lamella managed corlib (from scratch). -- System.Threading.Tasks.Task
#if LAMELLA_SURFACE_NETFX_4_0
namespace System.Threading.Tasks
{
    /// <summary>An operation that may complete with a result, a fault or cancellation.</summary>
    public class Task
    {
        private const int Pending = 0;
        internal const int Succeeded = 1;
        private const int Faulted = 2;
        private const int Canceled = 3;

        // The release write publishes the result or exception to an awaiter's
        // acquire read, even when the await needs no lock (ECMA-335 I.12.6.7).
        private volatile int _state;
        private Exception _exception;
        private Action _first;
        private TaskContinuation _continuations;
        private Task _next;

        private static Task _completedTask;

        // Every producer constructs a task before accepting callbacks.
        // Reserve the threads and both helper delegates here so a full
        // heap cannot prevent delivery. A trimmed image keeps every type
        // initializer. Binding the delegates in one would keep the task
        // callbacks even in a program with no tasks.
#if LAMELLA_SURFACE_THREADS && LAMELLA_SURFACE_NETFX_4_5
        internal Task() { Interlocked.PrepareTaskHelper(); }
#else
        private static bool InCallback;
        private static Task PendingTasks;
        private static Task PendingMark;
        internal Task() { }
#endif

        /// <summary>Whether the operation has finished.</summary>
        public bool IsCompleted { get { return _state != Pending; } }

        /// <summary>Whether the operation ended with a fault.</summary>
        public bool IsFaulted { get { return _state == Faulted; } }

#if LAMELLA_SURFACE_NETCORE_2_0
        /// <summary>Whether the operation succeeded.</summary>
        public bool IsCompletedSuccessfully { get { return _state == Succeeded; } }
#endif

        internal CancellationToken CancellationToken
        {
            get
            {
                if (_state == Canceled) return ((OperationCanceledException)_exception).CancellationToken;
                return CancellationToken.None;
            }
        }

#if LAMELLA_SURFACE_NETFX_4_5
        public static Task CompletedTask
        {
            get
            {
                if (_completedTask == null)
                {
                    Task task = new Task();
                    task.SetResult();
                    _completedTask = task;
                }
                return _completedTask;
            }
        }
#endif

#if LAMELLA_SURFACE_NETFX_4_5
        public System.Runtime.CompilerServices.TaskAwaiter GetAwaiter()
        {
            return new System.Runtime.CompilerServices.TaskAwaiter(this);
        }

#if LAMELLA_SURFACE_THREADS
        public static Task Delay(int millisecondsDelay)
        {
            if (millisecondsDelay < -1) throw new ArgumentOutOfRangeException("millisecondsDelay");
            if (millisecondsDelay == 0) return CompletedTask;
            Task task = new Task();
            if (millisecondsDelay == Timeout.Infinite) return task;
            new DelayCompletion(task, millisecondsDelay);
            return task;
        }
#endif
#endif

#if LAMELLA_SURFACE_THREADS
        // Wait and Result wrap a task's fault in AggregateException.
        // Awaiters propagate the original exception (ECMA-334 7th ed. §12.9.8).
        /// <summary>Blocks until the task finishes.</summary>
        /// <exception cref="AggregateException">The operation faulted or was canceled.</exception>
        public void Wait()
        {
            ParkUntilSettled();
            ThrowIfFaultedAggregate();
        }

        // A timeout returns false. A completed task reports the same fault
        // as the unbounded overload, including when the timeout is zero.
        /// <summary>Waits for the task up to the specified time limit.</summary>
        /// <param name="millisecondsTimeout">The limit in milliseconds, or -1 to wait indefinitely.</param>
        /// <returns>Whether the operation finished before the timeout.</returns>
        /// <exception cref="AggregateException">The operation faulted or was canceled.</exception>
        public bool Wait(int millisecondsTimeout)
        {
            if (millisecondsTimeout < -1) throw new ArgumentOutOfRangeException("millisecondsTimeout");
            if (!ParkFor(millisecondsTimeout)) return false;
            ThrowIfFaultedAggregate();
            return true;
        }

        // Unbounded waits need no clock. Keeping the timed path separate
        // lets a program that only waits for completion link without one.
        internal void ParkUntilSettled()
        {
            if (IsCompleted) return;
#if LAMELLA_SURFACE_NETFX_4_5
            RunPutOff(Nested);
#endif
            lock (this)
            {
                while (!IsCompleted) Monitor.Wait(this);
            }
        }

        private bool ParkFor(int millisecondsTimeout)
        {
            if (millisecondsTimeout < 0)
            {
                ParkUntilSettled();
                return true;
            }
            if (IsCompleted) return true;
            if (millisecondsTimeout == 0) return false;
            int start = Environment.TickCount;
#if LAMELLA_SURFACE_NETFX_4_5
            RunPutOff(Nested);
#endif
            lock (this)
            {
                while (!IsCompleted)
                {
                    int elapsed = unchecked(Environment.TickCount - start);
                    if (elapsed >= millisecondsTimeout) return false;
                    if (!Monitor.Wait(this, millisecondsTimeout - elapsed)) return false;
                }
            }
            return true;
        }
#else
        // Blocking the only thread prevents the producer from running.
        // A suspension can still return to its caller (runtime async draft I.8.4.5).
        internal void ParkUntilSettled()
        {
#if LAMELLA_SURFACE_RUNTIME_ASYNC
            if (!IsCompleted) throw new PlatformNotSupportedException("Blocking while waiting for a task requires thread support.");
#else
            if (!IsCompleted) throw new PlatformNotSupportedException();
#endif
        }
#endif

        internal const string AlreadySettled = "An attempt was made to transition a task to a final state when it had already completed.";

        internal void SetResult()
        {
            if (!TryPublish(Succeeded, null)) RefuseSecondResult();
            Dispatch(this, Nested);
        }

        // Every completion calls Dispatch itself, once the lock and the frame
        // that held it are gone. The frames of a completion stay on the stack
        // for as long as its callback runs, and a thread of a compiled program
        // can have as little as 1 KB for all of them.
        internal static void RefuseSecondResult() { throw new InvalidOperationException(AlreadySettled); }

        // Both forms of async method report an exception escaping the body
        // through the returned task (runtime async draft I.8.4.5). Retaining
        // the exception also retains its token without a second allocation.
        internal void SetAsyncException(Exception exception)
        {
            if (exception == null) throw new ArgumentNullException("exception");
            int state = exception is OperationCanceledException ? Canceled : Faulted;
            if (!TryPublish(state, exception)) RefuseSecondResult();
            Dispatch(this, Nested);
        }

        // An explicit producer can fault a task with any exception, including
        // one that would cancel an async method.
        internal bool TrySetException(Exception exception)
        {
            if (exception == null) throw new ArgumentNullException("exception");
            if (!TryPublish(Faulted, exception)) return false;
            Dispatch(this, Nested);
            return true;
        }

        private bool TryPublish(int state, Exception exception)
        {
#if LAMELLA_SURFACE_THREADS
            lock (this)
#endif
            {
                if (IsCompleted) return false;
                PublishLocked(state, exception);
            }
            return true;
        }

        // Publication transfers the whole queue to the winning producer.
        // Later registrations see the final state and leave the queue
        // alone (ECMA-335 I.12.6.5). Invoke only after releasing the lock.
        internal void PublishLocked(int state, Exception exception)
        {
            _exception = exception;
            _state = state;
#if LAMELLA_SURFACE_THREADS
            Monitor.PulseAll(this);
#endif
        }

        // The task holds the first callback. Reserve every further link
        // at registration so an accepted wait can resume on a full heap
        // (runtime async draft I.8.4.5).
        internal void AddContinuation(Action continuation)
        {
            if (continuation == null) throw new ArgumentNullException("continuation");
            if (!IsCompleted)
            {
#if LAMELLA_SURFACE_THREADS
                lock (this)
#endif
                {
                    if (!IsCompleted)
                    {
                        if (_first == null) _first = continuation;
                        else _continuations = new TaskContinuation(continuation, _continuations);
                        return;
                    }
                }
            }
#if LAMELLA_SURFACE_THREADS && LAMELLA_SURFACE_NETFX_4_5
            // The task has completed already. So the callback belongs neither to
            // the code that completed it nor to the code that adds it here, which
            // may hold a lock. Another thread runs it, if the runtime has one.
            if (TakenOver(null, Nested))
            {
                Task late = new Task();
                late._continuations = new TaskContinuation(continuation, null);
                if (TakenOver(late, Nested)) return;
            }
#endif
            continuation();
        }

        // The code that completes a task runs its first callback, on its own
        // stack and before it goes on. So a program finds what the callback did
        // as soon as SetResult returns, on every thread and however many
        // callbacks are nested. That holds for an async method too, because an
        // awaiter that the program wrote can resume it from anywhere. Another
        // thread runs the other callbacks of the task (TakenOver).
        //
        // A thread keeps the tasks whose callbacks it has still to run in one
        // list, the newest in front. A callback may only run what stands in
        // front of the mark, which is what it has completed itself. The others
        // belong to the callbacks below it on the stack. Running one of them
        // here would put it in the middle of a lock that this callback holds
        // (ECMA-335 I.12.6.5). When the thread blocks, the interpreter hands
        // the list to another thread.
        //
        // Only where the stack ends does a task stay in the list until the
        // callback that completed it has returned. The runtime knows where that
        // is and passes another number in place of Nested: the interpreter PutOff,
        // for its call stack and a board's memory, and compiled code NoRoom, for
        // the space left on the stack of this thread. The outermost call always
        // runs its callbacks, because nothing below it would.
        internal const int Nested = Int32.MaxValue;
        private const int PutOff = 1;
        private const int NoRoom = 2;

#if LAMELLA_SURFACE_THREADS && LAMELLA_SURFACE_NETFX_4_5
        internal static void Dispatch(Task task, int limit)
        {
            Thread thread = task.Join(limit);
            if (thread == null) return;
            if (!thread.InCallback)
            {
                RunAll(thread);
                return;
            }
            if (limit == NoRoom)
            {
                Thread.StandBy(thread);
                return;
            }
            // Nothing but this call and the one that completed the task stays
            // on the stack while a nested callback runs. A second thread of a
            // compiled program can have 1 KB for all of them. An exception goes
            // straight to the code that completed the task, and what is left in
            // the list runs further down.
            Task mark = thread.PendingMark;
            do TakeNext(thread)();
            while (HasNext(thread, mark));
            thread.PendingMark = mark;
        }

        // Asked behind each callback. What the helper has taken over from it
        // comes before the next one, and before the code behind SetResult.
        private static bool HasNext(Thread thread, Task mark)
        {
            if (Thread.Served == thread) Thread.WaitForHelper(thread);
            while (thread.PendingTasks != mark && PassOn(ref thread.PendingTasks, ref thread.PendingMark)) { }
            return thread.PendingTasks != mark && thread.PendingTasks != null;
        }

        // Asked in front of each callback. If the first one of the task in front
        // has run, the others can need a lock that this thread holds, or wait
        // for what it does next. So another thread runs them, and only them: the
        // list can hold tasks whose first callback has still to run here.
        private static bool PassOn(ref Task list, ref Task mark)
        {
            Task front = list;
            if (front == null || front._first != null) return false;
            Task next = front._next;
            front._next = null;
            if (!TakenOver(front, Nested))
            {
                front._next = next;
                return false;
            }
            list = next;
            mark = next;
            return true;
        }

        // The interpreter passes PutOff if another thread runs the callbacks of
        // this task from now on. There can be none, without memory for it or on
        // a board whose threads for callbacks are all busy. Then this one runs
        // them, as the thread that completed the task does in a compiled program.
        // Null asks whether any other thread could run callbacks here.
        private static bool TakenOver(Task others, int limit) { return limit == PutOff; }

        // Puts this task into the list of the thread. Returns the thread when
        // its callbacks are to run now.
        private Thread Join(int limit)
        {
            // Zero starts a separate turn with a list taken from a thread
            // that blocked. If this one blocks too, a third thread has the
            // list by now.
            if (limit == 0)
            {
                RunSeparately(this);
                return null;
            }
            if (_first == null) return null;
            Thread thread = Thread.TaskThread();
            _next = thread.PendingTasks;
            thread.PendingTasks = this;
            return limit == PutOff && thread.InCallback ? null : thread;
        }

        private static Action TakeNext(Thread thread)
        {
            return Take(ref thread.PendingTasks, ref thread.PendingMark);
        }

        internal static void RunAll(Thread thread)
        {
            Invoke(ref thread.PendingTasks, ref thread.PendingMark, ref thread.InCallback);
            if (Thread.Served == thread) Thread.WaitForHelper(thread);
        }

        // Moves the tasks that the callback running on one thread has completed
        // to the list of another one, in the order of their completion.
        internal static void Move(Thread from, Thread to)
        {
            Task front = from.PendingTasks;
            Task turned = null;
            while (front != null && front != from.PendingMark)
            {
                Task next = front._next;
                front._next = turned;
                turned = front;
                front = next;
            }
            from.PendingTasks = front;
            to.PendingTasks = turned;
        }

        private static void RunSeparately(Task list)
        {
            Task tasks = list;
            Task mark = null;
            bool running = false;
            Invoke(ref tasks, ref mark, ref running);
        }

        // A callback that is about to wait can be waiting for a task that it
        // has put off itself. With a lock in its hands it must not run that
        // here, because it can have taken the lock after it completed the task.
        // The interpreter passes PutOff then, and hands the list to another
        // thread when this one blocks. In a compiled program the helper takes
        // it, if there is a place for another thread.
        private static void RunPutOff(int limit)
        {
            if (limit == PutOff) return;
            Thread thread = Thread.TaskThread();
            if (thread.HasHelper) return;
            Task mark = thread.PendingMark;
            while (HasNext(thread, mark)) TakeNext(thread)();
            thread.PendingMark = mark;
        }
#else
        internal static void Dispatch(Task task, int limit)
        {
            if (task._first == null) return;
            task._next = PendingTasks;
            PendingTasks = task;
            if (!InCallback) Invoke(ref PendingTasks, ref PendingMark, ref InCallback);
            else if (limit > NoRoom)
            {
                Task mark = PendingMark;
                while (PendingTasks != mark) Take(ref PendingTasks, ref PendingMark)();
                PendingMark = mark;
            }
        }
#endif

        // The outermost call on a thread. It runs all that is left when a
        // callback throws, and the exception goes on after that.
        private static void Invoke(ref Task list, ref Task mark, ref bool running)
        {
            running = true;
            mark = list;
            Exception failure = null;
            while (list != null)
            {
#if LAMELLA_SURFACE_THREADS && LAMELLA_SURFACE_NETFX_4_5
                if (PassOn(ref list, ref mark)) continue;
#endif
                Action callback = Take(ref list, ref mark);
                try { callback(); }
                catch (Exception error) { if (failure == null) failure = error; }
            }
            mark = null;
            running = false;
            if (failure != null) throw failure;
        }

        // Takes the next callback out of a list that has one. What the callback
        // before it has put off stands in front of the mark, the newest first,
        // and runs in the order of completion.
        private static Action Take(ref Task list, ref Task mark)
        {
            Task front = list;
            if (front != mark)
            {
                Task newest = front;
                Task turned = null;
                while (front != null && front != mark)
                {
                    Task next = front._next;
                    front._next = turned;
                    turned = front;
                    front = next;
                }
                newest._next = front;
                front = turned;
                list = front;
            }
            Action callback = front._first;
            if (front._continuations != null)
                callback = TaskContinuation.Take(ref front._first, ref front._continuations);
            if (front._continuations == null)
            {
                front._first = null;
                list = front._next;
                front._next = null;
            }
            mark = list;
            return callback;
        }

        // An await rethrows the original object so the caller's handlers
        // see its type and identity (ECMA-335 I.12.4.2.5).
        internal void ThrowIfFaulted()
        {
            if (_exception != null) throw _exception;
        }

        // Wait and Result wrap the original fault. Construct the wrapper
        // here so completing or awaiting the task needs no such allocation.
        internal void ThrowIfFaultedAggregate()
        {
            if (_state == Canceled) throw new AggregateException(new TaskCanceledException(this));
            if (_exception != null) throw new AggregateException(_exception);
        }
    }
}
#endif
