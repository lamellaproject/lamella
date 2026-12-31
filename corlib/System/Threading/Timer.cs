// Lamella managed corlib (from scratch). -- System.Threading.Timer
#if LAMELLA_SURFACE_THREADS
namespace System.Threading
{
    public sealed class Timer : MarshalByRefObject, IDisposable
    {
        private const uint SliceMilliseconds = 50;

        // Timer reserves the all-ones delay for Timeout.Infinite. Every smaller
        // unsigned millisecond count is a finite delay, including those above Int32.MaxValue.
        private const uint Infinite = uint.MaxValue;

        private TimerCallback _callback;
        private object _state;
        private object _lock;
        private uint _dueTime;
        private uint _period;
        private int _changes;
        private bool _disposed;

        public Timer(TimerCallback callback, object state, int dueTime, int period)
        {
            CheckTimes(dueTime, period);
            Initialize(callback, state, unchecked((uint)dueTime), unchecked((uint)period));
        }

        public Timer(TimerCallback callback, object state, TimeSpan dueTime, TimeSpan period)
        {
            Initialize(callback, state, Milliseconds(dueTime, "dueTime"), Milliseconds(period, "period"));
        }

        private void Initialize(TimerCallback callback, object state, uint dueTime, uint period)
        {
            if (callback == null) throw new ArgumentNullException("callback");
            _callback = callback;
            _state = state;
            _lock = new object();
            _dueTime = dueTime;
            _period = period;
            Thread thread = new Thread(new ThreadStart(RunLoop));
            thread.IsBackground = true;
            thread.Start();
        }

        // Integer division truncates toward zero even without floating-point support.
        // Validate the full Int64 count before mapping -1 to Infinite.
        private static uint Milliseconds(TimeSpan time, string name)
        {
            long millis = time.Ticks / TimeSpan.TicksPerMillisecond;
            if (millis < Timeout.Infinite || millis >= Infinite)
            {
                string bound = millis < Timeout.Infinite
                    ? "') must be greater than or equal to '-1'."
                    : "') must be less than or equal to '4294967294'.";
                throw new ArgumentOutOfRangeException(name, millis, name + " ('" + millis.ToString() + bound);
            }
            return unchecked((uint)millis);
        }

        private static void CheckTimes(int dueTime, int period)
        {
            if (dueTime < Timeout.Infinite) throw new ArgumentOutOfRangeException("dueTime", dueTime,
                "dueTime ('" + Int32.Decimal(dueTime) + "') must be greater than or equal to '-1'.");
            if (period < Timeout.Infinite) throw new ArgumentOutOfRangeException("period", period,
                "period ('" + Int32.Decimal(period) + "') must be greater than or equal to '-1'.");
        }

        private void RunLoop()
        {
            Monitor.Enter(_lock);
            try
            {
                while (!_disposed)
                {
                    if (_dueTime == Infinite)
                    {
                        Monitor.Wait(_lock);
                        continue;
                    }
                    if (!WaitDue()) continue;
                    _dueTime = _period == 0 ? Infinite : _period;
                    Monitor.Exit(_lock);
#if LAMELLA_CSHARP_1_AND_2_RULES && !LAMELLA_SURFACE_NETFX_2_0
                    // With the class library of C# 1 an exception that a callback does not catch ends this thread
                    // and not the program. The timer goes on with another thread.
                    bool returned = false;
                    try
                    {
                        _callback(_state);
                        returned = true;
                    }
                    finally
                    {
                        if (!returned)
                        {
                            Thread next = new Thread(new ThreadStart(RunLoop));
                            next.IsBackground = true;
                            next.Start();
                        }
                        Monitor.Enter(_lock);
                    }
#else
                    try
                    {
                        _callback(_state);
                    }
                    finally
                    {
                        Monitor.Enter(_lock);
                    }
#endif
                }
            }
            finally
            {
                Monitor.Exit(_lock);
            }
        }

        // Return true if the delay expires before Change or Dispose. Use the clock to
        // count late wakeups. Where TickCount stays at zero, count the requested sleeps.
        private bool WaitDue()
        {
            int changes = _changes;
            uint due = _dueTime;
            int start = Environment.TickCount;
            uint slept = 0;
            uint previous = 0;
            while (true)
            {
                // A wrap of the elapsed count exceeds every finite timer delay.
                uint byClock = unchecked((uint)(Environment.TickCount - start));
                if (byClock < previous) return true;
                previous = byClock;
                uint elapsed = byClock > slept ? byClock : slept;
                if (elapsed >= due) return true;
                uint slice = due - elapsed;
                if (slice > SliceMilliseconds) slice = SliceMilliseconds;
                Monitor.Exit(_lock);
                try
                {
                    Thread.Sleep((int)slice);
                }
                finally
                {
                    Monitor.Enter(_lock);
                }
                slept = slept + slice;
                if (_disposed || _changes != changes) return false;
            }
        }

        public bool Change(int dueTime, int period)
        {
            CheckTimes(dueTime, period);
            return ChangeMilliseconds(unchecked((uint)dueTime), unchecked((uint)period));
        }

        public bool Change(TimeSpan dueTime, TimeSpan period)
        {
            return ChangeMilliseconds(Milliseconds(dueTime, "dueTime"), Milliseconds(period, "period"));
        }

        private bool ChangeMilliseconds(uint dueTime, uint period)
        {
            Monitor.Enter(_lock);
            try
            {
                _dueTime = dueTime;
                _period = period;
                _changes = _changes + 1;
                Monitor.Pulse(_lock);
            }
            finally
            {
                Monitor.Exit(_lock);
            }
            return true;
        }

        public void Dispose()
        {
            Monitor.Enter(_lock);
            try
            {
                _disposed = true;
                Monitor.Pulse(_lock);
            }
            finally
            {
                Monitor.Exit(_lock);
            }
        }
    }
}
#endif
