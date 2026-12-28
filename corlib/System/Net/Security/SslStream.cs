// Lamella managed corlib (from scratch). -- System.Net.Security.SslStream
#if LAMELLA_SURFACE_NET_TLS
using System.IO;
using System.Security.Authentication;
using System.Security.Cryptography.X509Certificates;

namespace System.Net.Security
{
    /// <summary>Encrypts and authenticates data exchanged over an underlying stream.</summary>
    /// <remarks>
    /// <para>On a board, the firmware's TLS engines, rustls and Mbed TLS, act as clients
    /// only, so <c>AuthenticateAsServer</c> throws <see cref="NotSupportedException"/> when
    /// it is given a certificate.</para>
    /// <para>On a board, set the clock before the first connection, for example with
    /// <c>Lamella.Net.Time.SystemClock.SyncOnce</c>. A certificate is valid only between two
    /// dates, and a board has no clock that runs while it is off. Until the clock is set,
    /// <c>AuthenticateAsClient</c> throws <see cref="AuthenticationException"/>, and a validation
    /// callback is given <c>SslPolicyErrors.RemoteCertificateChainErrors</c>.</para>
    /// <para>To restrict the TLS versions, use the <c>AuthenticateAsClient</c> overload that
    /// takes <c>enabledSslProtocols</c>. This class has no <c>SslClientAuthenticationOptions</c>
    /// overload, no <c>AuthenticateAsClientAsync</c> and no <c>ShutdownAsync</c>, so a program
    /// cannot pass an application protocol (ALPN) list. Closing an authenticated stream sends
    /// a close alert if it can and then releases the session.</para>
    /// <para>The rustls engine cannot check a P-521 signature, in a certificate chain or in
    /// the server's handshake. It checks P-384, Ed25519 and RSA signatures, but a client
    /// certificate for it needs an ECDSA P-256 key. It cannot sign with a P-384 or Ed25519 key.
    /// Unless the firmware is built with RSA client keys, it refuses an RSA key:
    /// <c>AuthenticateAsClient</c> throws <see cref="AuthenticationException"/> before it sends
    /// anything, and the message says what to use instead. The Mbed TLS engine accepts an RSA
    /// key.</para>
    /// <para>Firmware built with the <c>tls-rustls-rsa-client-keys</c> feature accepts an RSA key
    /// on the rustls engine too. The feature is off by default because the time that the engine's
    /// RSA signing takes depends on the private key, so whoever measures that time over many
    /// connections, the server or somebody else on the network, may be able to work out the key.
    /// Leave the feature off unless a server accepts only client certificates with RSA keys and you
    /// cannot use the Mbed TLS engine.</para>
    /// <para>The validation callback runs after the client has sent its handshake messages, as
    /// .NET's <c>SslStream</c> does on Windows. So if you supply a client certificate, the server
    /// receives it, and the client's signature, before the callback can reject the server. The
    /// stream carries no application data until the callback accepts the server. If the
    /// certificate must not reach a server that the callback would reject, do not supply it.</para>
    /// <para>After authentication, when the connection ends between complete TLS records, a
    /// read returns zero once the data already received has been read. Without a close alert
    /// from the server, that zero does not show that the whole message arrived, so check the
    /// length or end marker that your protocol defines. When the connection ends during the
    /// handshake or partway through a record, the call throws <see cref="IOException"/>. With
    /// the rustls engine on a board, an end partway through a session ticket that the server
    /// sends after the handshake also throws <see cref="IOException"/>, where the desktop's
    /// engine returns zero.</para>
    /// </remarks>
#if LAMELLA_NET_2_0
    public
#else
    internal
#endif
    class SslStream : Stream
    {
        private const int TlsBufferSize = 16640;
        private const int OutgoingBufferSize = 4096;
        private const int PeerCertBufferSize = 2048;
        private const int ServerUnsupported = -2;
        private int _stack;
        private const int VerifySystemRoots = 0;
        private const int VerifyReport = 3;
        private const int StateEstablished = 1;
        private const int StateClosed = 2;
        private const int StateError = 3;
        private const int PlainClosed = -2;
        private const int PlainFailed = -1;
        private const int FlagDatesUnchecked = 1;
        private const int FlagChainErrors = 2;
        private const int FlagNameMismatch = 4;
        private const int FlagReportPresent = 8;

        private Stream _inner;
        private bool _leaveInnerStreamOpen;
        private RemoteCertificateValidationCallback _validationCallback;
        private int _tls;
        private const int Unused = 0;
        private const int Authenticating = 1;
        private const int Authenticated = 2;
        private const int AuthenticationFailed = 3;
        private const int Disposed = 4;
        private int _authenticationState;
        private bool _failed;
        private bool _transportEnded;
        private byte[] _xfer;
        private byte[] _outgoing;

        public SslStream(Stream innerStream) : this(innerStream, false, null) { }

        public SslStream(Stream innerStream, bool leaveInnerStreamOpen)
            : this(innerStream, leaveInnerStreamOpen, null) { }

#if LAMELLA_NET_2_0
        public
#else
        internal
#endif
        SslStream(
            Stream innerStream,
            bool leaveInnerStreamOpen,
            RemoteCertificateValidationCallback userCertificateValidationCallback)
        {
            _inner = innerStream;
            _leaveInnerStreamOpen = leaveInnerStreamOpen;
            _validationCallback = userCertificateValidationCallback;
            _tls = -1;
            _stack = TlsNative.DefaultStack();
        }

        public bool IsAuthenticated { get { return _authenticationState == Authenticated; } }
        public bool IsEncrypted { get { return IsAuthenticated; } }

        private void ThrowIfDisposed()
        {
            if (_authenticationState == Disposed)
                throw new ObjectDisposedException("SslStream", "The stream has been disposed.");
        }

        private int ChangeState(int expected, int next)
        {
#if LAMELLA_SURFACE_THREADS
            return System.Threading.Interlocked.CompareExchange(ref _authenticationState, next, expected);
#else
            int previous = _authenticationState;
            if (previous == expected) _authenticationState = next;
            return previous;
#endif
        }

        // Authentication owns the handle until it publishes success. If
        // disposal intervenes, the authenticating caller still releases it.
        private void BeginAuthentication()
        {
            if (ChangeState(Unused, Authenticating) == Unused) return;
            ThrowIfDisposed();
            throw new InvalidOperationException("Authentication has already started on this stream.");
        }

        // A failure before the session exists has sent nothing, so the stream
        // can authenticate again, as .NET allows. Any later failure is final.
        private void EndAuthentication(bool success)
        {
            int next = success ? Authenticated : (_tls < 0 ? Unused : AuthenticationFailed);
            int previous = ChangeState(Authenticating, next);
            if (success && previous == Authenticating) return;
            if (_tls >= 0) ReleaseSession();
            if (success) ThrowIfDisposed();
        }

        private void ReleaseSession()
        {
            TlsNative.CloseTls(_tls);
            _tls = -1;
        }

        public void AuthenticateAsClient(string targetHost)
        {
            BeginAuthentication();
            bool success = false;
            try
            {
                AuthenticateClient(targetHost, null, null, 0, false);
                success = true;
            }
            finally
            {
                EndAuthentication(success);
            }
        }

#if LAMELLA_NET_2_0
        /// <summary>
        /// Authenticates the client side of the connection to <paramref name="targetHost"/>, presenting a
        /// certificate from <paramref name="clientCertificates"/> if the server asks for one: the first
        /// that carries its private key, as one made by <c>X509Certificate2.CreateFromPem</c> does. With no
        /// such certificate the client presents none, and a server that requires one refuses the handshake.
        /// </summary>
        /// <param name="targetHost">The server's name, sent in the handshake and checked against its certificate.</param>
        /// <param name="clientCertificates">The certificates the client may present; may be <see langword="null"/>.</param>
        /// <param name="enabledSslProtocols">
        /// The protocol versions to allow, or <see cref="SslProtocols.None"/> for the TLS engine's own choice.
        /// The client can negotiate only versions allowed by both this mask and the engine.
        /// The rustls engine supports TLS 1.2 and TLS 1.3, and the Mbed TLS engine supports TLS 1.2.
        /// </param>
        /// <param name="checkCertificateRevocation">
        /// Whether the server certificate's revocation status must be known. This runtime's TLS engines do
        /// not check revocation, so <see langword="true"/> reports the status as unknown: a
        /// <see cref="SslPolicyErrors.RemoteCertificateChainErrors"/> a validation callback can accept,
        /// and without one the handshake fails.
        /// </param>
        /// <exception cref="AuthenticationException">
        /// The handshake failed because the server sent a fatal alert, the certificate was
        /// untrusted or the engine supports none of the allowed protocol versions.
        /// For a reported fatal alert, the message includes its name when recognized
        /// or its number otherwise.
        /// </exception>
        public void AuthenticateAsClient(
            string targetHost,
            X509CertificateCollection clientCertificates,
            SslProtocols enabledSslProtocols,
            bool checkCertificateRevocation)
        {
            BeginAuthentication();
            bool success = false;
            try
            {
                AuthenticateWithOptions(targetHost, clientCertificates, enabledSslProtocols, checkCertificateRevocation);
                success = true;
            }
            finally
            {
                EndAuthentication(success);
            }
        }

        private void AuthenticateWithOptions(
            string targetHost,
            X509CertificateCollection clientCertificates,
            SslProtocols enabledSslProtocols,
            bool checkCertificateRevocation)
        {
            byte[] chain = null;
            byte[] key = null;
            if ((object)clientCertificates != null)
            {
                for (int i = 0; i < clientCertificates.Count; i++)
                {
                    X509Certificate2 candidate = clientCertificates[i] as X509Certificate2;
                    if ((object)candidate != null && (object)candidate.GetClientKeyPem() != null)
                    {
                        chain = candidate.RawData;
                        key = candidate.GetClientKeyPem();
                        break;
                    }
                }
            }
            AuthenticateClient(targetHost, chain, key, (int)enabledSslProtocols, checkCertificateRevocation);
        }
#endif

        private const int IdentityUnsupported = -2;
        private const int IdentityCertificateUnreadable = -3;
        private const int IdentityKeyUnreadable = -4;
        private const int IdentityKeyMismatch = -5;
        private const int IdentityRsaKeyRefused = -6;

        private void AuthenticateClient(string targetHost, byte[] chain, byte[] key, int protocols, bool revocationRequested)
        {
            _xfer = new byte[TlsBufferSize];
            _outgoing = new byte[OutgoingBufferSize];
            int verifyMode = VerifySystemRoots;
            if ((object)_validationCallback != null) verifyMode = VerifyReport;
            int config;
            if ((object)chain == null)
            {
                config = TlsNative.ClientConfig(_stack, verifyMode, protocols, null);
            }
            else
            {
                config = TlsNative.ClientConfigIdentity(_stack, verifyMode, protocols, null, chain, key);
                if (config == IdentityUnsupported)
                    throw new AuthenticationException("This TLS engine cannot present a client certificate.");
                if (config == IdentityCertificateUnreadable)
                    throw new AuthenticationException("The client certificate could not be read.");
                if (config == IdentityKeyUnreadable)
                    throw new AuthenticationException("The client certificate's private key could not be read.");
                if (config == IdentityKeyMismatch)
                    throw new AuthenticationException("The client certificate's private key is not the certificate's.");
                if (config == IdentityRsaKeyRefused)
                    throw new AuthenticationException(
                        "This TLS engine was built without RSA client keys. Use a certificate with an ECDSA P-256 key, the Mbed TLS engine, or a build with RSA client keys turned on (see the TLS guide).");
            }
            if (config < 0) throw new AuthenticationException("Could not build the TLS client configuration.");
            _tls = TlsNative.ClientNew(config, targetHost);
            if (_tls < 0) throw new AuthenticationException("Could not start the TLS client session.");
            Handshake();
            int flags = TlsNative.SessionFlags(_tls);
            SslPolicyErrors errors = SslPolicyErrors.None;
            if ((flags & FlagReportPresent) == 0)
            {
                errors |= SslPolicyErrors.RemoteCertificateChainErrors;
            }
            if ((flags & (FlagDatesUnchecked | FlagChainErrors)) != 0)
            {
                errors |= SslPolicyErrors.RemoteCertificateChainErrors;
            }
            if ((flags & FlagNameMismatch) != 0)
            {
                errors |= SslPolicyErrors.RemoteCertificateNameMismatch;
            }
            if (revocationRequested)
            {
                errors |= SslPolicyErrors.RemoteCertificateChainErrors;
            }
            if ((object)_validationCallback != null)
            {
                X509Certificate peer = GetPeerCertificate();
                if ((object)peer == null)
                {
                    errors |= SslPolicyErrors.RemoteCertificateNotAvailable;
                }
                bool accepted = _validationCallback(this, peer, new X509Chain(), errors);
                ThrowIfDisposed();
                if (!accepted)
                {
                    RejectPeer();
                    throw new AuthenticationException("The remote certificate was rejected by the provided RemoteCertificateValidationCallback.");
                }
            }
            else if (errors != SslPolicyErrors.None)
            {
                RejectPeer();
                if (revocationRequested)
                {
                    throw new AuthenticationException(
                        "The remote certificate's revocation status could not be checked, and no validation callback accepted it.");
                }
                throw new AuthenticationException(
                    "The remote certificate's validity dates could not be verified (no clock) and no validation callback accepted them.");
            }
        }

#if LAMELLA_NET_2_0
        public void AuthenticateAsServer(X509Certificate serverCertificate)
        {
            if ((object)serverCertificate == null) throw new ArgumentNullException("serverCertificate");
            BeginAuthentication();
            bool success = false;
            try
            {
                AuthenticateServer(serverCertificate);
                success = true;
            }
            finally
            {
                EndAuthentication(success);
            }
        }

        private void AuthenticateServer(X509Certificate serverCertificate)
        {
            _xfer = new byte[TlsBufferSize];
            _outgoing = new byte[OutgoingBufferSize];
            byte[] identity;
            string password;
            X509Certificate2 identityCert = serverCertificate as X509Certificate2;
            if ((object)identityCert != null)
            {
                identity = identityCert.GetIdentityBytes();
                password = identityCert.GetIdentityPassword();
            }
            else
            {
                identity = serverCertificate.GetRawCertData();
                password = "";
            }
            if ((object)identity == null) identity = new byte[0];
            int config = TlsNative.ServerConfig(_stack, identity, password);
            if (config == ServerUnsupported)
                throw new NotSupportedException("This TLS engine supports clients only.");
            if (config < 0) throw new AuthenticationException("Could not build the TLS server configuration.");
            _tls = TlsNative.ServerNew(config);
            if (_tls < 0) throw new AuthenticationException("Could not start the TLS server session.");
            Handshake();
        }
#endif

        private void Handshake()
        {
            while (true)
            {
                int state = TlsNative.Process(_tls);
                bool sent = FlushOutgoing(true);
                ThrowIfDisposed();
                if (state == StateError) throw HandshakeFailed();
                // Draining a flight can advance an unbuffered engine through
                // Finished. Check its new state before waiting for input.
                if (sent) continue;
                // Handle Finished and a close alert in the same read
                // (RFC 8446 sections 4.4.4 and 6.1). Closed here means
                // the handshake completed. The caller checks the trust report.
                if (state == StateEstablished || state == StateClosed) return;
                int received = _inner.Read(_xfer, 0, _xfer.Length);
                if (received <= 0) throw new IOException("The connection closed during the TLS handshake.");
                FeedIncoming(received);
            }
        }

        // Include the peer's alert only when the engine reported one.
        private AuthenticationException HandshakeFailed()
        {
            int alert = TlsNative.PeerAlert(_tls);
            if (alert <= 0) return new AuthenticationException("The TLS handshake failed.");
            return new AuthenticationException(
                "Authentication failed because the remote party sent a TLS alert: '" + AlertName(alert) + "'.");
        }

        private static string AlertName(int alert)
        {
            switch (alert)
            {
                case 10: return "UnexpectedMessage";
                case 20: return "BadRecordMac";
                case 21: return "DecryptionFailed";
                case 22: return "RecordOverflow";
                case 30: return "DecompressionFail";
                case 40: return "HandshakeFailure";
                case 42: return "BadCertificate";
                case 43: return "UnsupportedCert";
                case 44: return "CertificateRevoked";
                case 45: return "CertificateExpired";
                case 46: return "CertificateUnknown";
                case 47: return "IllegalParameter";
                case 48: return "UnknownCA";
                case 49: return "AccessDenied";
                case 50: return "DecodeError";
                case 51: return "DecryptError";
                case 60: return "ExportRestriction";
                case 70: return "ProtocolVersion";
                case 71: return "InsuffientSecurity";
                case 80: return "InternalError";
                case 90: return "UserCanceled";
                case 100: return "NoRenegotiation";
                case 110: return "UnsupportedExt";
                default: return alert.ToString();
            }
        }

        private bool FlushOutgoing(bool mayWait)
        {
#if LAMELLA_SURFACE_THREADS
            if (mayWait) System.Threading.Monitor.Enter(_outgoing);
            else if (!System.Threading.Monitor.TryEnter(_outgoing)) return false;
            try
            {
                return DrainEngine();
            }
            finally
            {
                System.Threading.Monitor.Exit(_outgoing);
            }
#else
            return DrainEngine();
#endif
        }

        private bool DrainEngine()
        {
            bool sent = false;
            while (TlsNative.WantsWrite(_tls) != 0)
            {
                int produced = TlsNative.WriteTls(_tls, _outgoing, 0, _outgoing.Length);
                if (produced <= 0) break;
                _inner.Write(_outgoing, 0, produced);
                sent = true;
            }
            _inner.Flush();
            return sent;
        }

        private int FeedIncoming(int count)
        {
            int fed = 0;
            int state = StateEstablished;
            while (fed < count)
            {
                int consumed = TlsNative.ReadTls(_tls, _xfer, fed, count - fed);
                fed += consumed;
                state = TlsNative.Process(_tls);
                if (state == StateError || consumed == 0) break;
            }
            return state;
        }

        private IOException SessionFailed()
        {
            _failed = true;
            // An engine can queue a fatal alert while reporting failure.
            if (TlsNative.WantsWrite(_tls) != 0) FlushOutgoing(false);
            return new IOException("The TLS session failed, so the data received may be incomplete.");
        }

        private X509Certificate GetPeerCertificate()
        {
            byte[] probe = new byte[PeerCertBufferSize];
            int length = TlsNative.PeerCert(_tls, probe);
            if (length <= 0) return null;
            if (length > probe.Length)
            {
                probe = new byte[length];
                length = TlsNative.PeerCert(_tls, probe);
                if (length <= 0 || length > probe.Length) return null;
            }
            byte[] der = new byte[length];
            Array.CopyAsStored(probe, der, length);
            return new X509Certificate(der);
        }

        public override bool CanRead { get { return IsAuthenticated; } }
        public override bool CanWrite { get { return IsAuthenticated; } }
        public override bool CanSeek { get { return false; } }
        public override long Length { get { throw new NotSupportedException(); } }
        public override long Position
        {
            get { throw new NotSupportedException(); }
            set { throw new NotSupportedException(); }
        }

        private void ValidateTransfer(byte[] buffer, int offset, int count)
        {
            ThrowIfDisposed();
            if (!IsAuthenticated) throw new InvalidOperationException("The stream is not authenticated.");
            // A zero count skips the native transfer that would report a failed session.
            if (_failed || (count == 0 && TlsNative.Process(_tls) == StateError)) throw SessionFailed();
            if ((object)buffer == null) throw new ArgumentNullException("buffer");
            if (offset < 0 || offset > buffer.Length) throw new ArgumentOutOfRangeException("offset");
            if (count < 0 || count > buffer.Length - offset) throw new ArgumentOutOfRangeException("count");
        }

        public override int Read(byte[] buffer, int offset, int count)
        {
            ValidateTransfer(buffer, offset, count);
            if (count == 0) return 0;
            while (true)
            {
                int plain = TlsNative.ReadPlain(_tls, buffer, offset, count);
                if (plain > 0) return plain;
                if (plain == PlainClosed) return 0;
                if (plain == PlainFailed || _transportEnded) throw SessionFailed();
                FlushOutgoing(false);
                int received = _inner.Read(_xfer, 0, _xfer.Length);
                if (received <= 0)
                {
                    // Report EOF once. ReadPlain must drain any remaining data
                    // before returning a closed read or reporting truncation.
                    _transportEnded = true;
                    TlsNative.ReadTls(_tls, _xfer, 0, 0);
                    if (TlsNative.Process(_tls) == StateError) throw SessionFailed();
                    continue;
                }
                if (FeedIncoming(received) == StateError) throw SessionFailed();
            }
        }

        public override void Write(byte[] buffer, int offset, int count)
        {
            ValidateTransfer(buffer, offset, count);
            int written = 0;
            bool stalled = false;
            while (written < count)
            {
                int queued = TlsNative.WritePlain(_tls, buffer, offset + written, count - written);
                if (queued < 0) throw SessionFailed();
                written += queued;
                FlushOutgoing(true);
                if (queued == 0)
                {
                    if (stalled) throw new IOException("The TLS engine took none of the data to write.");
                    stalled = true;
                }
                else
                {
                    stalled = false;
                }
            }
        }

        public override void Flush() { _inner.Flush(); }
        public override long Seek(long offset, SeekOrigin origin) { throw new NotSupportedException(); }
        public override void SetLength(long value) { throw new NotSupportedException(); }

        // The engine completed its handshake even if local policy refused
        // the peer. Request an orderly close while the session is still live.
        private void RejectPeer()
        {
            TryNotifyClose();
            try
            {
                Close();
            }
            catch (Exception)
            {
                // Preserve the authentication error if the inner close fails.
            }
        }

        private void TryNotifyClose()
        {
            try
            {
                TlsNative.CloseNotify(_tls);
                FlushOutgoing(false);
            }
            catch (Exception)
            {
                // Transport failure during shutdown must still allow release.
            }
        }

        protected override void Dispose(bool disposing)
        {
#if LAMELLA_SURFACE_THREADS
            int previous = System.Threading.Interlocked.Exchange(ref _authenticationState, Disposed);
#else
            int previous = _authenticationState;
            _authenticationState = Disposed;
#endif
            if (previous == Disposed) return;
            if (previous == Authenticated)
            {
                if (disposing) TryNotifyClose();
                ReleaseSession();
            }
            if (disposing && !_leaveInnerStreamOpen) _inner.Close();
            base.Dispose(disposing);
        }
    }
}
#endif
