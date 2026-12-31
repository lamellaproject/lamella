// Lamella managed corlib (from scratch). -- System.Net.Dns
#if LAMELLA_SURFACE_NET
using System.Net.Sockets;

namespace System.Net
{
#if LAMELLA_SURFACE_NETFX_2_0
    public static class Dns
#else
    public sealed class Dns
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private Dns() { }
#endif

        [Lamella.Runtime.RuntimeProvided] private static int ResolveHost(string host, byte[] buffer, int[] lengths) { return 0; }

        private const int MaxAddresses = 8;

#if LAMELLA_SURFACE_NETFX_2_0
        public static IPAddress[] GetHostAddresses(string hostNameOrAddress)
#else
        private static IPAddress[] GetHostAddresses(string hostNameOrAddress)
#endif
        {
            if ((object)hostNameOrAddress == null) throw new ArgumentNullException("hostNameOrAddress");
            IPAddress[] addresses = TryGetHostAddresses(hostNameOrAddress);
            if (addresses == null) throw new SocketException(HostNotFound);
            return addresses;
        }

        internal const string HostNotFound = "No such host is known.";

        internal static IPAddress[] TryGetHostAddresses(string hostNameOrAddress)
        {
            IPAddress literal;
            if (IPAddress.TryParseInternal(hostNameOrAddress, out literal))
            {
                IPAddress[] single = new IPAddress[1];
                single[0] = literal;
                return single;
            }
            byte[] buffer = new byte[16 * MaxAddresses];
            int[] lengths = new int[MaxAddresses];
            int count = ResolveHost(hostNameOrAddress, buffer, lengths);
            if (count <= 0) return null;
            IPAddress[] result = new IPAddress[count];
            for (int i = 0; i < count; i++)
            {
                byte[] octets = new byte[lengths[i]];
                for (int j = 0; j < lengths[i]; j++) octets[j] = buffer[i * 16 + j];
                result[i] = IPAddress.FromOwnedOctets(octets);
            }
            return result;
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public static IPHostEntry GetHostEntry(string hostNameOrAddress)
#else
        private static IPHostEntry GetHostEntry(string hostNameOrAddress)
#endif
        {
            IPAddress[] addresses = GetHostAddresses(hostNameOrAddress);
            IPHostEntry entry = new IPHostEntry();
            entry.HostName = hostNameOrAddress;
            entry.AddressList = addresses;
            entry.Aliases = new string[0];
            return entry;
        }

        public static IPHostEntry GetHostByName(string hostName) { return GetHostEntry(hostName); }
        public static IPHostEntry Resolve(string hostName) { return GetHostEntry(hostName); }
    }
}
#endif
