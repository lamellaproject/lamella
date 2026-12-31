// Lamella managed corlib (from scratch). -- System.Net.Sockets.Socket
#if LAMELLA_SURFACE_NET
namespace System.Net.Sockets
{
    public class Socket
    {
        private int _handle;
        private IPEndPoint _bindEndPoint;
        private SocketType _socketType;
        private int _receiveTimeout;
        private int _armedReceiveTimeout;
#if LAMELLA_SURFACE_THREADS
        private readonly object _sending = new object();
#endif

        private const int WouldBlock = -1;
        private const int SockError = -2;

#if LAMELLA_SURFACE_NETFX_2_0
        public int ReceiveTimeout
        {
            get { return _receiveTimeout; }
            set { _receiveTimeout = value < 0 ? 0 : value; }
        }
#endif

        private void ArmReceiveTimeout()
        {
            if (_handle >= 0 && _armedReceiveTimeout != _receiveTimeout)
            {
                SetRecvTimeout(_handle, _receiveTimeout);
                _armedReceiveTimeout = _receiveTimeout;
            }
        }

        public Socket(AddressFamily addressFamily, SocketType socketType, ProtocolType protocolType)
        {
            _socketType = socketType;
            _handle = -1;
        }

        private Socket(int handle) { _handle = handle; }

        public void Connect(EndPoint remoteEP)
        {
            IPEndPoint endpoint = (IPEndPoint)remoteEP;
            int handle = ConnectStart(endpoint.Address.Octets, endpoint.Port);
            if (handle < 0) throw new SocketException();
            _handle = handle;
            int result;
            while ((result = ConnectPoll(_handle)) == WouldBlock) { }
            if (result == SockError) throw new SocketException();
        }

        public void Bind(EndPoint localEP)
        {
            IPEndPoint endpoint = (IPEndPoint)localEP;
            if (_socketType == SocketType.Dgram)
            {
                int handle = UdpBind(endpoint.Address.Octets, endpoint.Port);
                if (handle < 0) throw new SocketException();
                _handle = handle;
            }
            else
            {
                _bindEndPoint = endpoint;
            }
        }

        public int SendTo(byte[] buffer, int offset, int size, SocketFlags socketFlags, EndPoint remoteEP)
        {
            RequireRange(buffer, offset, size);
            IPEndPoint endpoint = (IPEndPoint)remoteEP;
            int sent;
            while ((sent = UdpSendTo(_handle, buffer, offset, size, endpoint.Address.Octets, endpoint.Port)) == WouldBlock) { }
            if (sent == SockError) throw new SocketException();
            return sent;
        }

        public int SendTo(byte[] buffer, EndPoint remoteEP)
        {
            return SendTo(buffer, 0, LengthOf(buffer), SocketFlags.None, remoteEP);
        }

        public int ReceiveFrom(byte[] buffer, ref EndPoint remoteEP)
        {
            RequireRange(buffer, 0, LengthOf(buffer));
            byte[] senderAddr = new byte[16];
            int[] senderMeta = new int[2];
            ArmReceiveTimeout();
            int deadline = unchecked(Environment.TickCount + _receiveTimeout);
            int received;
            while ((received = UdpReceiveFrom(_handle, buffer, 0, buffer.Length, senderAddr, senderMeta)) == WouldBlock)
            {
                if (_receiveTimeout > 0 && unchecked(Environment.TickCount - deadline) >= 0)
                    throw new SocketException("The receive timed out.");
            }
            if (received == SockError) throw new SocketException();
            int addrLength = senderMeta[0];
            byte[] address = new byte[addrLength];
            for (int i = 0; i < addrLength; i++) address[i] = senderAddr[i];
            remoteEP = new IPEndPoint(IPAddress.FromOwnedOctets(address), senderMeta[1]);
            return received;
        }

        public void Listen(int backlog)
        {
            int handle = ListenStart(_bindEndPoint.Address.Octets, _bindEndPoint.Port, backlog);
            if (handle < 0) throw new SocketException();
            _handle = handle;
        }

        public Socket Accept()
        {
            int handle;
            while ((handle = AcceptPoll(_handle)) == WouldBlock) { }
            if (handle == SockError) throw new SocketException();
            return new Socket(handle);
        }

        public int Send(byte[] buffer) { return SendCore(buffer, 0, LengthOf(buffer)); }

        public int Send(byte[] buffer, int offset, int size, SocketFlags socketFlags)
        {
            return SendCore(buffer, offset, size);
        }

        private int SendCore(byte[] buffer, int offset, int size)
        {
            RequireRange(buffer, offset, size);
#if LAMELLA_SURFACE_THREADS
            lock (_sending)
#endif
            {
                int sent = 0;
                do
                {
                    int part;
                    while ((part = SendPoll(_handle, buffer, offset + sent, size - sent)) == WouldBlock) { }
                    if (part == SockError) throw new SocketException();
                    sent += part;
                }
                while (sent < size);
                return sent;
            }
        }

        private static void RequireRange(byte[] buffer, int offset, int size)
        {
            if ((object)buffer == null) throw new ArgumentNullException("buffer");
            if (offset < 0 || offset > buffer.Length) throw new ArgumentOutOfRangeException("offset");
            if (size < 0 || size > buffer.Length - offset) throw new ArgumentOutOfRangeException("size");
        }

        private static int LengthOf(byte[] buffer) { return (object)buffer == null ? 0 : buffer.Length; }

        public int Receive(byte[] buffer) { return ReceiveCore(buffer, 0, LengthOf(buffer)); }

        public int Receive(byte[] buffer, int offset, int size, SocketFlags socketFlags)
        {
            return ReceiveCore(buffer, offset, size);
        }

        private int ReceiveCore(byte[] buffer, int offset, int size)
        {
            RequireRange(buffer, offset, size);
            ArmReceiveTimeout();
            int deadline = unchecked(Environment.TickCount + _receiveTimeout);
            int received;
            while ((received = ReceivePoll(_handle, buffer, offset, size)) == WouldBlock)
            {
                if (_receiveTimeout > 0 && unchecked(Environment.TickCount - deadline) >= 0)
                    throw new SocketException("The receive timed out.");
            }
            if (received == SockError) throw new SocketException();
            return received;
        }

        public EndPoint LocalEndPoint
        {
            get { return new IPEndPoint(IPAddress.Loopback, LocalPort(_handle)); }
        }

        public void Close()
        {
            if (_handle >= 0)
            {
                CloseSocket(_handle);
                _handle = -1;
            }
        }

        [Lamella.Runtime.RuntimeProvided] private static int ConnectStart(byte[] addr, int port) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int ConnectPoll(int handle) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int ListenStart(byte[] addr, int port, int backlog) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int AcceptPoll(int handle) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int SendPoll(int handle, byte[] buffer, int offset, int count) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int ReceivePoll(int handle, byte[] buffer, int offset, int count) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int LocalPort(int handle) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static void SetRecvTimeout(int handle, int millis) { }
        [Lamella.Runtime.RuntimeProvided] private static void CloseSocket(int handle) { }
        [Lamella.Runtime.RuntimeProvided] private static int UdpBind(byte[] addr, int port) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int UdpSendTo(int handle, byte[] buffer, int offset, int count, byte[] addr, int port) { return 0; }
        [Lamella.Runtime.RuntimeProvided] private static int UdpReceiveFrom(int handle, byte[] buffer, int offset, int count, byte[] senderAddr, int[] senderMeta) { return 0; }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static int UdpMaxDatagram(int handle) { return 65536; }

        internal int MaxDatagram
        {
            get { return UdpMaxDatagram(_handle); }
        }
    }
}
#endif
