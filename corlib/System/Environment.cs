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

        /// <summary>The host's line terminator. A board uses a carriage return and a line feed.</summary>
        public static string NewLine { get { return UsesLineFeed() ? "\n" : "\r\n"; } }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static bool UsesLineFeed() { return false; }

        // A board sends a single line feed to its console and debug channels.
        internal static string ConsoleNewLine { get { return HasEnvironment() ? NewLine : "\n"; } }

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

        /// <summary>The value of a process variable, or null if absent. A board has no variables.</summary>
        /// <exception cref="ArgumentNullException">The host supplies an environment and the name is null.</exception>
        public static string GetEnvironmentVariable(string variable)
        {
            if ((object)variable == null && HasEnvironment()) throw new ArgumentNullException("variable");
            return GetEnvironmentVariableCore(variable);
        }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static bool HasEnvironment() { return false; }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static string GetEnvironmentVariableCore(string variable) { return null; }

        /// <summary>A new dictionary of process variables with their original names.
        /// Changes to this dictionary leave the process environment alone.</summary>
        public static Collections.IDictionary GetEnvironmentVariables()
        {
            string[] entries = GetEnvironmentEntries();
            Collections.Hashtable variables = new Collections.Hashtable();
            if ((object)entries != null)
            {
                for (int i = 0; i < entries.Length; i += 2)
                {
                    if (!variables.Contains(entries[i])) variables.Add(entries[i], entries[i + 1]);
                }
            }
            return variables;
        }

        // Each name is followed by its value. A board has no entries.
        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static string[] GetEnvironmentEntries() { return null; }

        /// <summary>A copy of the program path and its arguments. A board has no command line.</summary>
        public static string[] GetCommandLineArgs()
        {
            string[] args = GetCommandLineArgsCore();
            return (object)args == null ? new string[0] : args;
        }

        /// <summary>The program path and arguments with quoting, or an empty string on a board.</summary>
        public static string CommandLine
        {
            get
            {
                string line = GetCommandLineCore();
                return (object)line == null ? "" : line;
            }
        }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static string[] GetCommandLineArgsCore() { return null; }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static string GetCommandLineCore() { return null; }

        /// <summary>Ends the entire interpreted program and reports its status to the host.</summary>
        [Lamella.Runtime.RuntimeProvided]
        public static void Exit(int exitCode) { throw new NotSupportedException(); }

#if LAMELLA_SURFACE_NET_5_0
        private static OperatingSystem s_osVersion;

        /// <summary>The desktop operating system, or <c>Other 1.0.0.0</c> on a board or in a browser.</summary>
        public static OperatingSystem OSVersion
        {
            get
            {
                if ((object)s_osVersion == null) s_osVersion = ReadOSVersion();
                return s_osVersion;
            }
        }

        private static OperatingSystem ReadOSVersion()
        {
            if (!HasEnvironment()) return new OperatingSystem(PlatformID.Other, new Version(1, 0, 0, 0));
            int[] parts = new int[5];
            string servicePack = GetOSVersionCore(parts);
            if ((object)servicePack == null) throw new InvalidOperationException("The operating system version is unavailable.");
            Version version = parts[4] < 0
                ? new Version(parts[1], parts[2], parts[3])
                : new Version(parts[1], parts[2], parts[3], parts[4]);
            return new OperatingSystem((PlatformID)parts[0], version, servicePack);
        }

        // The host fills the platform, major, minor, build and revision in order.
        // A revision of -1 leaves the version at three components.
        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static string GetOSVersionCore(int[] parts) { return null; }
#endif
    }
}
