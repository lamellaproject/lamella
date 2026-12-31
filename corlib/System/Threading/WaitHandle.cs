// Lamella managed corlib (from scratch). -- System.Threading.WaitHandle
#if LAMELLA_SURFACE_WAIT_HANDLES
namespace System.Threading
{
    public abstract class WaitHandle : MarshalByRefObject, IDisposable
    {
        public const int WaitTimeout = 258;

        private static readonly object coordinator = new object();
        private bool signaled;
        private bool closed;
        private readonly bool autoReset;

        internal WaitHandle(bool initialState, bool autoReset)
        {
            signaled = initialState;
            this.autoReset = autoReset;
        }

        public virtual bool WaitOne()
        {
            lock (coordinator)
            {
                ThrowIfClosed();
                while (!signaled)
                {
                    Monitor.Wait(coordinator);
                }
                if (autoReset)
                {
                    signaled = false;
                }
                return true;
            }
        }

        public virtual bool WaitOne(int millisecondsTimeout, bool exitContext)
        {
            CheckTimeout(millisecondsTimeout);
            lock (coordinator)
            {
                ThrowIfClosed();
                int start = Environment.TickCount;
                while (!signaled)
                {
                    int remaining = Remaining(start, millisecondsTimeout);
                    if (remaining == 0) return false;
                    if (!Monitor.Wait(coordinator, remaining)) return false;
                }
                if (autoReset)
                {
                    signaled = false;
                }
                return true;
            }
        }

        private static int Remaining(int start, int total)
        {
            if (total < 0) return total;
            int elapsed = Environment.TickCount - start;
            if (elapsed >= total) return 0;
            return total - elapsed;
        }

        public virtual void Close()
        {
            lock (coordinator)
            {
                closed = true;
            }
        }

        private void ThrowIfClosed()
        {
            if (closed)
            {
                const string name = "Microsoft.Win32.SafeHandles.SafeWaitHandle";
                throw new ObjectDisposedException(name,
                    "Cannot access a disposed object." + Environment.NewLine + "Object name: '" + name + "'.");
            }
        }

#if LAMELLA_SURFACE_NETFX_4_0
        public void Dispose()
#else
        void IDisposable.Dispose()
#endif
        {
            Close();
        }

        public static bool WaitAll(WaitHandle[] waitHandles)
        {
            lock (coordinator)
            {
                CheckHandles(waitHandles, true, Timeout.Infinite);
                while (true)
                {
                    bool all = true;
                    for (int i = 0; i < waitHandles.Length; i++)
                    {
                        if (!waitHandles[i].signaled)
                        {
                            all = false;
                            break;
                        }
                    }
                    if (all)
                    {
                        for (int i = 0; i < waitHandles.Length; i++)
                        {
                            if (waitHandles[i].autoReset)
                            {
                                waitHandles[i].signaled = false;
                            }
                        }
                        return true;
                    }
                    Monitor.Wait(coordinator);
                }
            }
        }

        public static bool WaitAll(WaitHandle[] waitHandles, int millisecondsTimeout, bool exitContext)
        {
            lock (coordinator)
            {
                CheckHandles(waitHandles, true, millisecondsTimeout);
                int start = Environment.TickCount;
                while (true)
                {
                    bool all = true;
                    for (int i = 0; i < waitHandles.Length; i++)
                    {
                        if (!waitHandles[i].signaled)
                        {
                            all = false;
                            break;
                        }
                    }
                    if (all)
                    {
                        for (int i = 0; i < waitHandles.Length; i++)
                        {
                            if (waitHandles[i].autoReset)
                            {
                                waitHandles[i].signaled = false;
                            }
                        }
                        return true;
                    }
                    int remaining = Remaining(start, millisecondsTimeout);
                    if (remaining == 0) return false;
                    if (!Monitor.Wait(coordinator, remaining)) return false;
                }
            }
        }

        public static int WaitAny(WaitHandle[] waitHandles)
        {
            lock (coordinator)
            {
                CheckHandles(waitHandles, false, Timeout.Infinite);
                while (true)
                {
                    for (int i = 0; i < waitHandles.Length; i++)
                    {
                        if (waitHandles[i].signaled)
                        {
                            if (waitHandles[i].autoReset)
                            {
                                waitHandles[i].signaled = false;
                            }
                            return i;
                        }
                    }
                    Monitor.Wait(coordinator);
                }
            }
        }

        public static int WaitAny(WaitHandle[] waitHandles, int millisecondsTimeout, bool exitContext)
        {
            lock (coordinator)
            {
                CheckHandles(waitHandles, false, millisecondsTimeout);
                int start = Environment.TickCount;
                while (true)
                {
                    for (int i = 0; i < waitHandles.Length; i++)
                    {
                        if (waitHandles[i].signaled)
                        {
                            if (waitHandles[i].autoReset)
                            {
                                waitHandles[i].signaled = false;
                            }
                            return i;
                        }
                    }
                    int remaining = Remaining(start, millisecondsTimeout);
                    if (remaining == 0) return WaitTimeout;
                    if (!Monitor.Wait(coordinator, remaining)) return WaitTimeout;
                }
            }
        }

        // A timeout is a number of milliseconds or Timeout.Infinite.
        private static void CheckTimeout(int millisecondsTimeout)
        {
            if (millisecondsTimeout < Timeout.Infinite) throw new ArgumentOutOfRangeException("millisecondsTimeout");
        }

        // WaitAll requires distinct objects. WaitAny accepts repeats and returns
        // the first matching index (ECMA-335 IV.5.3, System.Threading.WaitHandle).
        // One call waits for 64 handles at most, as in .NET.
        private static void CheckHandles(WaitHandle[] handles, bool waitAll, int millisecondsTimeout)
        {
            if (handles == null) throw new ArgumentNullException("waitHandles");
            if (handles.Length == 0)
                throw new ArgumentException("Waithandle array may not be empty.", "waitHandles");
            if (handles.Length > 64)
                throw new NotSupportedException("The number of WaitHandles must be less than or equal to 64.");
            CheckTimeout(millisecondsTimeout);

            for (int i = 0; i < handles.Length; i++)
            {
                if (handles[i] == null)
                    throw new ArgumentNullException("waitHandles[" + i.ToString() + "]",
                        "At least one element in the specified array was null.");
                handles[i].ThrowIfClosed();
            }

            // Check for repeats only after all handles are known to be open.
            // The length limit bounds this scan without allocating a second collection.
            if (!waitAll) return;
            for (int i = 1; i < handles.Length; i++)
            {
                for (int j = 0; j < i; j++)
                {
                    if (handles[i] == handles[j])
                        throw new DuplicateWaitObjectException("waitHandles[" + i.ToString() + "]");
                }
            }
        }

        internal void SetSignal()
        {
            lock (coordinator)
            {
                ThrowIfClosed();
                signaled = true;
                Monitor.PulseAll(coordinator);
            }
        }

        internal void ResetSignal()
        {
            lock (coordinator)
            {
                ThrowIfClosed();
                signaled = false;
            }
        }
    }
}
#endif
