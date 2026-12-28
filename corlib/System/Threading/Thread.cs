// Lamella managed corlib (from scratch). -- System.Threading.Thread
#if LAMELLA_SURFACE_THREADS
namespace System.Threading
{
    public sealed class Thread
    {
        private static readonly Thread _mainThread = new Thread();
        private ThreadStart _start;
        private int _id; // Zero before Start and for Main, negative during Start, then the scheduler id.
#if LAMELLA_SURFACE_NETFX_1_1
        private static int _lastManagedIndex;
        private readonly int _managedIndex;
#endif
        private string _name;
        private bool _isBackground;
        private ThreadPriority _priority = ThreadPriority.Normal;

        public Thread(ThreadStart start)
        {
            if (start == null) throw new ArgumentNullException("start");
            _start = start;
#if LAMELLA_SURFACE_NETFX_1_1
            _managedIndex = Interlocked.Increment(ref _lastManagedIndex);
#endif
        }

        private Thread() { } // Only the main thread has no start delegate.

        // A thread can start only once (ECMA-335 IV.5.3, Thread.Start).
        // Reserve it before asking the scheduler so two callers cannot both
        // start it. A full thread table leaves the thread unstarted.
        public void Start()
        {
            if (_start == null || Interlocked.CompareExchange(ref _id, -1, 0) != 0)
                throw new ThreadStateException("Thread is running or terminated; it cannot restart.");
            int id = StartThread(_start, _isBackground, this);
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
            set { RequireLiveState(); _isBackground = value; }
        }

        // Joining an unstarted thread is invalid. The main thread has no
        // start delegate and is already running (ECMA-335 IV.5.3, Thread.Join).
        private void RequireStarted()
        {
            while (_id < 0) YieldThread();
            if (_id == 0 && _start != null)
                throw new ThreadStateException("Thread has not been started.");
        }

        public void Join()
        {
            RequireStarted();
            JoinThread(_id);
        }

        public bool Join(int millisecondsTimeout)
        {
            if (millisecondsTimeout < Timeout.Infinite) throw new ArgumentOutOfRangeException("millisecondsTimeout");
            RequireStarted();
            if (millisecondsTimeout == 0) return !IsAlive;
            JoinThreadTimeout(_id, millisecondsTimeout);
            return !JoinTimedOut();
        }

        public bool Join(TimeSpan timeout)
        {
            long millis = timeout.Ticks / TimeSpan.TicksPerMillisecond;
            if (millis < Timeout.Infinite || millis > 2147483647L) throw new ArgumentOutOfRangeException("timeout");
            return Join((int)millis);
        }

        // Return the running Thread itself (ECMA-335 IV.5.3, Thread.CurrentThread).
        // Main has no Start call to supply its object to the scheduler.
        public static Thread CurrentThread
        {
            get
            {
                Thread current = GetCurrentThread();
                return current == null ? _mainThread : current;
            }
        }

#if LAMELLA_SURFACE_NETFX_1_1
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
            set { _name = value; }
        }

        public static AppDomain GetDomain() { return AppDomain.CurrentDomain; }

        public static void Sleep(int millisecondsTimeout)
        {
            if (millisecondsTimeout < Timeout.Infinite) throw new ArgumentOutOfRangeException("millisecondsTimeout");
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
            if (iterations > 0) YieldThread();
        }

#if LAMELLA_SURFACE_NETFX_4_0
        public static bool Yield() { YieldThread(); return true; }
#endif

        // The native scheduler passes the Thread to this entry point. The
        // interpreter starts the delegate directly. Both keep the Thread
        // reachable until its last invocation returns.
        private static void ThreadEntry(Thread thread) { thread._start(); }

        [Lamella.Runtime.RuntimeProvided] private static int StartThread(ThreadStart start, bool isBackground, Thread thread) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static Thread GetCurrentThread() { return null; }
        [Lamella.Runtime.RuntimeProvided] private static void JoinThread(int id) { }
        [Lamella.Runtime.RuntimeProvided] private static bool ThreadFinished(int id) { return false; }
        [Lamella.Runtime.RuntimeProvided] private static void JoinThreadTimeout(int id, int millisecondsTimeout) { }
        [Lamella.Runtime.RuntimeProvided] private static bool JoinTimedOut() { return false; }
        [Lamella.Runtime.RuntimeProvided] private static void YieldThread() { }
        [Lamella.Runtime.RuntimeProvided] private static void SleepThread(int millisecondsTimeout) { }
    }
}
#endif
