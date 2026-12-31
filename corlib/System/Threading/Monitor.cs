// Lamella managed corlib (from scratch). -- System.Threading.Monitor
#if LAMELLA_SURFACE_THREADS
namespace System.Threading
{
#if LAMELLA_SURFACE_NETFX_2_0
    public static class Monitor
#else
    public sealed class Monitor
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private Monitor() { }
#endif

        private static void RequireObject(object obj)
        {
            if (obj == null) throw new ArgumentNullException("obj");
        }

        public static void Enter(object obj)
        {
            RequireObject(obj);
            if (!TryEnterLock(obj)) WaitForLock(obj);
        }

        private static void WaitForLock(object obj)
        {
#if LAMELLA_SURFACE_NETFX_4_5
            Action call = WaitHelper.Call;
            if (call != null) call();
            EnterLock(obj);
            if (call != null) WaitHelper.EndWait();
#else
            EnterLock(obj);
#endif
        }

#if LAMELLA_SURFACE_NETFX_4_0
        // The lock statement starts with a clear flag (ECMA-334 §13.13).
        // Check it before the object and leave it unchanged if entry fails.
        public static void Enter(object obj, ref bool lockTaken)
        {
            if (lockTaken) throw new ArgumentException("Argument must be initialized to false", "lockTaken");
            RequireObject(obj);
            if (!TryEnterLock(obj)) WaitForLock(obj);
            lockTaken = true;
        }
#endif

        public static void Exit(object obj) { RequireObject(obj); ExitLock(obj); }

        public static bool TryEnter(object obj) { RequireObject(obj); return TryEnterLock(obj); }

#if LAMELLA_SURFACE_NETFX_4_5
        public static bool IsEntered(object obj) { RequireObject(obj); return IsEnteredLock(obj); }
#endif

        public static bool TryEnter(object obj, int millisecondsTimeout)
        {
            RequireObject(obj);
            if (millisecondsTimeout == Timeout.Infinite) { Enter(obj); return true; }
            if (millisecondsTimeout < 0) throw new ArgumentOutOfRangeException("millisecondsTimeout");
            if (TryEnterLock(obj)) return true;
            if (millisecondsTimeout == 0) return false;
#if LAMELLA_SURFACE_NETFX_4_5
            Action call = WaitHelper.Call;
            if (call != null) call();
            TryEnterLockTimeout(obj, millisecondsTimeout);
            if (call != null) WaitHelper.EndWait();
#else
            TryEnterLockTimeout(obj, millisecondsTimeout);
#endif
            return !WaitTimedOut();
        }

        public static bool Wait(object obj)
        {
            RequireObject(obj);
#if LAMELLA_SURFACE_NETFX_4_5
            Action call = WaitHelper.Call;
            if (call != null) call();
            WaitLock(obj);
            if (call != null) WaitHelper.EndWait();
#else
            WaitLock(obj);
#endif
            return true;
        }

        public static bool Wait(object obj, int millisecondsTimeout)
        {
            RequireObject(obj);
            if (millisecondsTimeout == Timeout.Infinite) return Wait(obj);
            if (millisecondsTimeout < 0) throw new ArgumentOutOfRangeException("millisecondsTimeout");
#if LAMELLA_SURFACE_NETFX_4_5
            Action call = WaitHelper.Call;
            if (call != null) call();
            WaitLockTimeout(obj, millisecondsTimeout);
            if (call != null) WaitHelper.EndWait();
#else
            WaitLockTimeout(obj, millisecondsTimeout);
#endif
            return !WaitTimedOut();
        }

        private static int TimeoutMilliseconds(TimeSpan timeout)
        {
            long milliseconds = timeout.Ticks / TimeSpan.TicksPerMillisecond;
            if (milliseconds == Timeout.Infinite) return Timeout.Infinite;
            if (milliseconds < 0 || milliseconds > Int32.MaxValue)
            {
                throw new ArgumentOutOfRangeException("timeout");
            }
            return (int)milliseconds;
        }

        public static bool TryEnter(object obj, TimeSpan timeout)
        {
            RequireObject(obj);
            return TryEnter(obj, TimeoutMilliseconds(timeout));
        }

        public static bool Wait(object obj, TimeSpan timeout)
        {
            RequireObject(obj);
            return Wait(obj, TimeoutMilliseconds(timeout));
        }

        public static void Pulse(object obj) { RequireObject(obj); PulseLock(obj); }

        public static void PulseAll(object obj) { RequireObject(obj); PulseAllLock(obj); }

        [Lamella.Runtime.RuntimeProvided] private static void EnterLock(object obj) { }
        [Lamella.Runtime.RuntimeProvided] private static void ExitLock(object obj) { }
        [Lamella.Runtime.RuntimeProvided] private static bool TryEnterLock(object obj) { return false; }
#if LAMELLA_SURFACE_NETFX_4_5
        [Lamella.Runtime.RuntimeProvided] private static bool IsEnteredLock(object obj) { return false; }
#endif
        [Lamella.Runtime.RuntimeProvided] private static void WaitLock(object obj) { }
        [Lamella.Runtime.RuntimeProvided] private static void WaitLockTimeout(object obj, int millisecondsTimeout) { }
        [Lamella.Runtime.RuntimeProvided] private static void TryEnterLockTimeout(object obj, int millisecondsTimeout) { }
        [Lamella.Runtime.RuntimeProvided] private static bool WaitTimedOut() { return false; }
        [Lamella.Runtime.RuntimeProvided] private static void PulseLock(object obj) { }
        [Lamella.Runtime.RuntimeProvided] private static void PulseAllLock(object obj) { }
    }
}
#endif
