// Lamella managed corlib (from scratch). -- System.Threading.ManualResetEvent
#if LAMELLA_SURFACE_WAIT_HANDLES
namespace System.Threading
{
#if LAMELLA_SURFACE_NETFX_2_0
    public sealed class ManualResetEvent : EventWaitHandle
    {
        public ManualResetEvent(bool initialState) : base(initialState, EventResetMode.ManualReset)
        {
        }
    }
#else
    public sealed class ManualResetEvent : WaitHandle
    {
        public ManualResetEvent(bool initialState) : base(initialState, false)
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
