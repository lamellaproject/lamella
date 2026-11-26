#if LAMELLA_SURFACE_WAIT_HANDLES && LAMELLA_SURFACE_NETFX_2_0
namespace System.Threading
{
    public enum EventResetMode
    {
        AutoReset = 0,
        ManualReset = 1
    }
}
#endif
