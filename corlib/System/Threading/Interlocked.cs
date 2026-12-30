// Lamella managed corlib (from scratch). -- System.Threading.Interlocked
#if LAMELLA_SURFACE_THREADS
namespace System.Threading
{
#if LAMELLA_SURFACE_NETFX_2_0
    public static class Interlocked
#else
    public sealed class Interlocked
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private Interlocked() { }
#endif

        public static int Increment(ref int location) { location = location + 1; return location; }
        public static int Decrement(ref int location) { location = location - 1; return location; }
#if LAMELLA_SURFACE_NETFX_2_0
        public static int Add(ref int location, int value) { location = location + value; return location; }
#endif

        public static int Exchange(ref int location, int value)
        {
            int original = location;
            location = value;
            return original;
        }

        public static int CompareExchange(ref int location, int value, int comparand)
        {
            int original = location;
            if (original == comparand) location = value;
            return original;
        }

#if LAMELLA_SURFACE_NETFX_4_5
        // Two threads can construct the first tasks at the same time, and an
        // allocation can fail. So this method makes all the objects first. The
        // constructor of Thread is not a member of this class, so another
        // thread can run in the middle of it and finish this work earlier.
        // Nothing is called between the second test and the last store, so
        // every thread finds all of the objects or none of them.
        internal static void PrepareTaskHelper()
        {
            if ((object)Thread.TaskThreads.CallHelper != null) return;
            Thread first = new Thread(true);
            Thread second = new Thread(true);
            Thread helper = new Thread(true);
            ThreadStart entry = new ThreadStart(Thread.Serve);
            Action call = new Action(Thread.BeginWait);
            if ((object)Thread.TaskThreads.CallHelper != null) return;
            helper._start = entry;
            Thread.TaskThreads.First = first;
            Thread.TaskThreads.Second = second;
            Thread.TaskThreads.Helper = helper;
            Thread.TaskThreads.CallHelper = call;
        }
#endif

#if LAMELLA_SURFACE_NETFX_2_0
        public static long Increment(ref long location) { location = location + 1; return location; }
        public static long Decrement(ref long location) { location = location - 1; return location; }
        public static long Add(ref long location, long value) { location = location + value; return location; }

        public static long Exchange(ref long location, long value)
        {
            long original = location;
            location = value;
            return original;
        }

        public static long CompareExchange(ref long location, long value, long comparand)
        {
            long original = location;
            if (original == comparand) location = value;
            return original;
        }
#endif
    }
}
#endif
