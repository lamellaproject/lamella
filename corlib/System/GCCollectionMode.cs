// Lamella managed corlib (from scratch). -- System.GCCollectionMode
#if LAMELLA_SURFACE_GC && LAMELLA_SURFACE_NETFX_3_5
namespace System
{
    /// <summary>How a collection that a program asks for is done (<see cref="GC"/>'s Collect).</summary>
    public enum GCCollectionMode
    {
        /// <summary>The default, which is a forced collection.</summary>
        Default = 0,

        /// <summary>The collection happens at once.</summary>
        Forced = 1,

        /// <summary>The collector may choose the moment.</summary>
        Optimized = 2,

#if LAMELLA_SURFACE_NET_7_0
        /// <summary>The collection gives back as much memory as it can.</summary>
        Aggressive = 3,
#endif
    }
}
#endif
