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
                Lamella.Runtime.WaitHandleErrors.Throw(new ObjectDisposedException(name,
                    "Cannot access a disposed object.\r\nObject name: '" + name + "'."));
            }
        }

        public void Dispose()
        {
            Close();
        }

        public static bool WaitAll(WaitHandle[] waitHandles)
        {
            lock (coordinator)
            {
                CheckHandlesOpen(waitHandles);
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
                CheckHandlesOpen(waitHandles);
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
                CheckHandlesOpen(waitHandles);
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
                CheckHandlesOpen(waitHandles);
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

        private static void CheckHandlesOpen(WaitHandle[] handles)
        {
            for (int i = 0; i < handles.Length; i++)
                handles[i].ThrowIfClosed();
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
