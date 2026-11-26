#if LAMELLA_SURFACE_WAIT_HANDLES && LAMELLA_SURFACE_NETFX_2_0
namespace System.Threading
{
    public class EventWaitHandle : WaitHandle
    {
        public EventWaitHandle(bool initialState, EventResetMode mode)
            : base(initialState, mode == EventResetMode.AutoReset)
        {
            if (mode != EventResetMode.AutoReset && mode != EventResetMode.ManualReset)
                Lamella.Runtime.WaitHandleErrors.Throw(new ArgumentException("Value of flags is invalid.", "mode"));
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
}
#endif
