// Lamella managed corlib (from scratch). -- System.Environment
namespace System
{
#if LAMELLA_SURFACE_NETFX_2_0
    public static class Environment
#else
    public sealed class Environment
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private Environment() { }
#endif

        public static string NewLine { get { return "\r\n"; } }

        /// <summary>The status reported when the entry point returns void (ECMA-335 6th ed
        /// IV.5.3).</summary>
        public static int ExitCode
        {
            get { return Lamella.Runtime.ProcessStatus.Code; }
            set { Lamella.Runtime.ProcessStatus.Code = value; }
        }

        public static int TickCount
        {
            [Lamella.Runtime.RuntimeProvided] get { return 0; }
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public static int ProcessorCount
        {
            [Lamella.Runtime.RuntimeProvided] get { return 0; }
        }
#endif

#if LAMELLA_SURFACE_NETFX_4_5
        /// <summary>The number of the thread that asks, which is <c>Thread.CurrentThread.ManagedThreadId</c>.</summary>
        public static int CurrentManagedThreadId
        {
#if LAMELLA_SURFACE_THREADS
            get { return System.Threading.Thread.CurrentThread.ManagedThreadId; }
#else
            get { return 1; }
#endif
        }
#endif

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        public static string GetEnvironmentVariable(string variable) { return null; }

#if LAMELLA_SURFACE_NET_5_0
        private static OperatingSystem s_osVersion;

        /// <summary>The operating system the program runs on: <c>Other 1.0.0.0</c> on a Lamella board, which runs no
        /// operating system .NET names.</summary>
        public static OperatingSystem OSVersion
        {
            get
            {
                if ((object)s_osVersion == null) s_osVersion = new OperatingSystem(PlatformID.Other, new Version(1, 0, 0, 0));
                return s_osVersion;
            }
        }
#endif
    }
}
