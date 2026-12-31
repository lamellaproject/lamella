// Lamella managed corlib (from scratch). -- System.Threading.Thread
#if LAMELLA_SURFACE_THREADS
namespace System.Threading
{
#if LAMELLA_SURFACE_NETFX_4_5
    // For a callback that finds no room on the stack of its thread, in a
    // compiled program. (The interpreter hands callbacks over itself.) It runs
    // when the callback before it has returned. If that one waits for it,
    // neither would ever go on. So a helper thread stands by from then on, and
    // a thread that waits says so, for the helper to run its callbacks on a
    // stack of its own. A thread that sleeps for a moment or yields goes on by
    // itself, and nobody may run its callbacks beside it. One that sleeps for
    // long counts as waiting, and one that does it again and again, as a loop
    // does that looks for a result.
    internal static class WaitHelper
    {
        // Null until a callback was put off. A program without tasks never sets
        // it, so it links none of the code that is behind it.
        internal static Action Call;
        private const int Patience = 10;

        internal static void EndWait()
        {
            Thread current = Thread.Running();
            if (current != null) current.Waits = false;
        }

        internal static void Pause(int milliseconds)
        {
            Thread current = Thread.Running();
            if (current == null) return;
            current.Waits = false;
            current.Pauses += 1 + milliseconds / 8;
            if (milliseconds < 0 || current.Pauses >= Patience)
            {
                current.Pauses = Patience;
                Call();
            }
        }
    }
#endif

    public sealed class Thread
    {
        private static readonly Thread _mainThread = new Thread();
        internal ThreadStart _start;
        private int _id; // Zero for Main or before Start, negative during Start, then the scheduler id.
#if LAMELLA_SURFACE_NETFX_2_0
        private static int _lastManagedIndex;
        private readonly int _managedIndex;
#endif
        private string _name;
        private bool _isBackground;
        private ThreadPriority _priority = ThreadPriority.Normal;
        private bool _settingsChanged;
#if LAMELLA_SURFACE_NETFX_4_5
        // The tasks whose callbacks this thread has still to run, and the
        // place in that list where those of the current callback end. A
        // callback can wait for a different producer, so each thread has its
        // own (ECMA-335 I.12.6.5). Task.Dispatch keeps them.
        internal bool InCallback;
        internal Tasks.Task PendingTasks;
        internal Tasks.Task PendingMark;

        // Whether this thread waits for others, and how much it has slept or
        // yielded since a callback was put off (WaitHelper).
        internal bool Waits;
        internal int Pauses;
        // The threads that have called the helper. The last one names itself.
        private Thread _nextFull;
        private static Thread _firstFull;
        // The one whose callbacks the helper runs now.
        internal static Thread Served;
        private static bool _helperRuns;

        // Main and every thread with a Start delegate already have an
        // object. The two runtime threads (pin callbacks and finalizers)
        // can first need theirs when delivering a fault on a full heap. The
        // first task makes them (Interlocked.PrepareTaskHelper). They have no
        // type initializer: if it failed for lack of memory, every later task
        // would fail too.
        internal static class TaskThreads
        {
            internal static Thread First;
            internal static Thread Second;
            internal static Thread Helper;
            internal static Action CallHelper;
        }

        internal static Thread Running() { return GetCurrentThread(_mainThread, null); }

        // Task.Dispatch comes here where the stack ends. All that the helper
        // needs was made in advance, because a collection has no room there. It
        // has its turn when a thread waits, yields or ends, because the scheduler
        // of a compiled program changes threads only then. If this one does not
        // wait, the helper ends and gives its place back.
        internal static void StandBy(Thread full)
        {
            full.Pauses = 0;
            WaitHelper.Call = TaskThreads.CallHelper;
            if (full._nextFull == null) AddToFull(full);
            if (!_helperRuns) _helperRuns = StartThread(null, full._isBackground, TaskThreads.Helper) >= 0;
        }

        private static void AddToFull(Thread full)
        {
            full._nextFull = _firstFull == null ? full : _firstFull;
            _firstFull = full;
        }

        internal static void BeginWait()
        {
            Thread current = TaskThread();
            current.Waits = true;
            // The helper can have ended while this thread slept. Or three
            // threads were alive when this one called it, so that it had no
            // place, and one of them has ended since.
            if (current.PendingTasks != current.PendingMark && (current._nextFull == null || !_helperRuns)) StandBy(current);
        }

        // Whether the helper comes to this thread when it waits.
        internal bool HasHelper { get { return _helperRuns && _nextFull != null; } }

        internal static void Serve()
        {
            Thread helper = TaskThreads.Helper;
            while (_firstFull != null)
            {
                Thread full = _firstFull;
                _firstFull = full._nextFull == full ? null : full._nextFull;
                full._nextFull = null;
                if (!full.Waits) continue;
                Tasks.Task.Move(full, helper);
                helper._isBackground = full._isBackground;
                Served = full;
                Tasks.Task.RunAll(helper);
                Release(helper);
            }
            _helperRuns = false;
        }

        private static void Release(Thread helper)
        {
            lock (helper)
            {
                Served = null;
                Monitor.PulseAll(helper);
            }
        }

        // The thread itself has gone on in the meantime. It must not leave the
        // completion before the callbacks have run.
        internal static void WaitForHelper(Thread full)
        {
            Thread helper = TaskThreads.Helper;
            lock (helper) { while (Served == full) Monitor.Wait(helper); }
        }

        private static int _taken;

        internal static Thread TaskThread()
        {
            Thread current = GetCurrentThread(_mainThread, null);
            return current != null ? current : TakeTaskThread();
        }

        private static Thread TakeTaskThread()
        {
            // A separate turn for deferred callbacks can itself complete a
            // task. Never share the queue of another live runtime thread.
            int index = Interlocked.Increment(ref _taken);
            Thread created = index == 1 ? TaskThreads.First :
                index == 2 ? TaskThreads.Second : new Thread(true);
            Thread current = GetCurrentThread(_mainThread, created);
            if (current != null) return current;
            ResetFinalizerThread(created);
            return created;
        }
#endif

        public Thread(ThreadStart start)
        {
            if (start == null) throw new ArgumentNullException("start");
            _start = start;
#if LAMELLA_SURFACE_NETFX_2_0
            _managedIndex = Interlocked.Increment(ref _lastManagedIndex);
#endif
        }

        private Thread() { } // Main has managed index zero.

        // A thread started by the runtime is already running and has no start delegate.
        internal Thread(bool isBackground)
        {
            // A runtime thread stays alive between callbacks. Its Join target
            // is reserved by the schedulers, separate from Main and workers.
            _id = Int32.MaxValue;
            _isBackground = isBackground;
#if LAMELLA_SURFACE_NETFX_2_0
            _managedIndex = Interlocked.Increment(ref _lastManagedIndex);
#endif
        }

        // A thread can start only once (ECMA-335 IV.5.3, Thread.Start).
        // Reserve it before asking the scheduler so two callers cannot both
        // start it. A full thread table leaves the thread unstarted.
        public void Start()
        {
            if (_start == null || Interlocked.CompareExchange(ref _id, -1, 0) != 0)
                throw new ThreadStateException("Thread is running or terminated; it cannot restart.");
            int id = StartThread(_start, _isBackground, this);
#if LAMELLA_SURFACE_NETFX_4_5
            // The helper can have the last place. It ends at its turn, unless a
            // thread waits for it.
            if (id < 0 && WaitHelper.Call != null)
            {
                YieldThread();
                id = StartThread(_start, _isBackground, this);
            }
#endif
            if (id < 0)
            {
                _id = 0;
                throw new OutOfMemoryException("Cannot start another thread: at most three run beside Main.");
            }
            _id = id;
        }

        // Both reading and writing these properties require a thread that
        // has not stopped (ECMA-335 IV.5.3, Thread.IsBackground and Thread.Priority).
        private bool Stopped { get { return _id > 0 && ThreadFinished(_id); } }

        private void RequireLiveState()
        {
            if (Stopped) throw new ThreadStateException("Thread is dead; state cannot be accessed.");
        }

        public bool IsBackground
        {
            get { RequireLiveState(); return _isBackground; }
            set { RequireLiveState(); _isBackground = value; _settingsChanged = true; }
        }

        // Joining an unstarted thread is invalid. Threads without a start
        // delegate are already running (ECMA-335 IV.5.3, Thread.Join).
        private void RequireStarted()
        {
            while (_id < 0) YieldThread();
            if (_id == 0 && _start != null)
                throw new ThreadStateException("Thread has not been started.");
        }

        public void Join()
        {
            RequireStarted();
#if LAMELLA_SURFACE_NETFX_4_5
            Action call = WaitHelper.Call;
            if (call != null) call();
            JoinThread(_id);
            if (call != null) WaitHelper.EndWait();
#else
            JoinThread(_id);
#endif
        }

        public bool Join(int millisecondsTimeout)
        {
            if (millisecondsTimeout < Timeout.Infinite)
            {
                string text = Int32.Decimal(millisecondsTimeout);
                throw new ArgumentOutOfRangeException("millisecondsTimeout", millisecondsTimeout,
                    "millisecondsTimeout ('" + text + "') must be greater than or equal to '-1'.");
            }
            RequireStarted();
            if (millisecondsTimeout == 0) return !IsAlive;
#if LAMELLA_SURFACE_NETFX_4_5
            Action call = WaitHelper.Call;
            if (call != null) call();
            JoinThreadTimeout(_id, millisecondsTimeout);
            if (call != null) WaitHelper.EndWait();
#else
            JoinThreadTimeout(_id, millisecondsTimeout);
#endif
            return !JoinTimedOut();
        }

        public bool Join(TimeSpan timeout)
        {
            long millis = timeout.Ticks / TimeSpan.TicksPerMillisecond;
            if (millis < Timeout.Infinite || millis > 2147483647L)
            {
                // The rejected value is the Int64 millisecond count before narrowing.
                string bound = millis < Timeout.Infinite
                    ? "') must be greater than or equal to '-1'."
                    : "') must be less than or equal to '2147483647'.";
                throw new ArgumentOutOfRangeException("timeout", millis, "timeout ('" + millis.ToString() + bound);
            }
            return Join((int)millis);
        }

        // Return the running Thread itself (ECMA-335 IV.5.3, Thread.CurrentThread).
        // Main supplies its static object and Start supplies a worker's.
        // A runtime thread gets its object on the first request. The scheduler
        // keeps it alive and returns it on subsequent calls. A finalizer
        // returns its previous owner on installation, so the library also
        // initializes its settings before the first callback sees it.
        public static Thread CurrentThread
        {
            get
            {
                Thread current = GetCurrentThread(_mainThread, null);
                if (current != null) return current;
                Thread created = new Thread(true);
                current = GetCurrentThread(_mainThread, created);
                if (current != null) return current;
                ResetFinalizerThread(created);
                return created;
            }
        }

        // Each finalizer runs with the same thread identity and fresh
        // settings. The initial name is null until a setting is changed.
        private static void ResetFinalizerThread(Thread thread)
        {
            thread._priority = ThreadPriority.Highest;
            thread._isBackground = true;
            if (thread._settingsChanged)
            {
                thread._name = ".NET Finalizer";
                thread._settingsChanged = false;
            }
        }

#if LAMELLA_SURFACE_NETFX_2_0
        // The managed id belongs to the object for its whole lifetime, including
        // time before Start. Main has index zero. The scheduler assigns its own
        // id only when a worker starts.
        public int ManagedThreadId { get { return _managedIndex + 1; } }
#endif

        public bool IsAlive
        {
            get
            {
                if (_id == 0) return _start == null;
                return !Stopped;
            }
        }

        private void RequireLivePriority()
        {
            if (Stopped) throw new ThreadStateException("Thread is dead; priority cannot be accessed.");
        }

        // The round-robin scheduler treats priority as advisory.
        public ThreadPriority Priority
        {
            get { RequireLivePriority(); return _priority; }
            set
            {
                RequireLivePriority();
                if (value < ThreadPriority.Lowest || value > ThreadPriority.Highest)
                    throw new ArgumentOutOfRangeException(null, "Value of flags is invalid.");
                _priority = value;
                _settingsChanged = true;
            }
        }

        // Only live and unstarted threads carry the Background flag. The
        // scheduler reports completion but does not expose individual wait states.
        public ThreadState ThreadState
        {
            get
            {
                if (Stopped) return ThreadState.Stopped;
                ThreadState state = _id == 0 && _start != null ? ThreadState.Unstarted : ThreadState.Running;
                if (_isBackground) state |= ThreadState.Background;
                return state;
            }
        }

        public string Name
        {
            get { return _name; }
            set { _name = value; _settingsChanged = true; }
        }

        public static AppDomain GetDomain() { return AppDomain.CurrentDomain; }

        public static void Sleep(int millisecondsTimeout)
        {
            if (millisecondsTimeout < Timeout.Infinite) throw new ArgumentOutOfRangeException("millisecondsTimeout");
#if LAMELLA_SURFACE_NETFX_4_5
            if (WaitHelper.Call != null)
            {
                WaitHelper.Pause(millisecondsTimeout);
                SleepThread(millisecondsTimeout);
                WaitHelper.EndWait();
                return;
            }
#endif
            SleepThread(millisecondsTimeout);
        }

        public static void Sleep(TimeSpan timeout)
        {
            long millis = timeout.Ticks / TimeSpan.TicksPerMillisecond;
            if (millis < Timeout.Infinite || millis > 2147483647L) throw new ArgumentOutOfRangeException("timeout");
            Sleep((int)millis);
        }

        public static void SpinWait(int iterations)
        {
            if (iterations > 0) GiveTurn();
        }

        private static void GiveTurn()
        {
#if LAMELLA_SURFACE_NETFX_4_5
            if (WaitHelper.Call != null)
            {
                WaitHelper.Pause(0);
                YieldThread();
                WaitHelper.EndWait();
                return;
            }
#endif
            YieldThread();
        }

#if LAMELLA_SURFACE_NETFX_4_0
        public static bool Yield() { GiveTurn(); return true; }
#endif

        // The native scheduler passes the Thread to this entry point. The
        // interpreter starts the delegate directly. Both keep the Thread
        // reachable until its last invocation returns.
        private static void ThreadEntry(Thread thread) { thread._start(); }

        [Lamella.Runtime.RuntimeProvided] private static int StartThread(ThreadStart start, bool isBackground, Thread thread) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static Thread GetCurrentThread(Thread main, Thread created) { return null; }
        [Lamella.Runtime.RuntimeProvided] private static void JoinThread(int id) { }
        [Lamella.Runtime.RuntimeProvided] private static bool ThreadFinished(int id) { return false; }
        [Lamella.Runtime.RuntimeProvided] private static void JoinThreadTimeout(int id, int millisecondsTimeout) { }
        [Lamella.Runtime.RuntimeProvided] private static bool JoinTimedOut() { return false; }
        [Lamella.Runtime.RuntimeProvided] private static void YieldThread() { }
        [Lamella.Runtime.RuntimeProvided] private static void SleepThread(int millisecondsTimeout) { }
    }
}
#endif
