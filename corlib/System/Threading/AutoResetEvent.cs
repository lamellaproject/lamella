// Lamella managed corlib (from scratch). -- System.Threading.AutoResetEvent
#if LAMELLA_SURFACE_WAIT_HANDLES
namespace System.Threading
{
#if LAMELLA_SURFACE_NETFX_2_0
    public sealed class AutoResetEvent : EventWaitHandle
    {
        public AutoResetEvent(bool initialState) : base(initialState, EventResetMode.AutoReset)
        {
        }
    }
#else
    public sealed class AutoResetEvent : WaitHandle
    {
        public AutoResetEvent(bool initialState) : base(initialState, true)
        {
        }

        public bool Set()
        {
            SetSignal();
            return true;
        }

        public bool Reset()
        {
            ResetSignal();
            return true;
        }
    }
#endif
}
#endif
