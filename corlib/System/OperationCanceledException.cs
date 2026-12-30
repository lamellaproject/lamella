#if LAMELLA_SURFACE_NETFX_4_0
using System.Threading;

namespace System
{
    /// <summary>Signals that an operation was canceled.</summary>
    public class OperationCanceledException : SystemException
    {
        private readonly CancellationToken _token;

        /// <summary>Creates an exception without a cancellation request.</summary>
        public OperationCanceledException() : base("The operation was canceled.") { }

        /// <summary>Identifies the cancellation request that stopped the operation.</summary>
        /// <param name="token">The token associated with the operation.</param>
        public OperationCanceledException(CancellationToken token) : this() { _token = token; }

        /// <summary>Describes the cancellation and identifies its request.</summary>
        /// <param name="message">The description of the cancellation.</param>
        /// <param name="token">The token associated with the operation.</param>
        public OperationCanceledException(string message, CancellationToken token) : base(message)
        {
            _token = token;
        }

        /// <summary>The token supplied with the exception.</summary>
        public CancellationToken CancellationToken { get { return _token; } }
    }
}
#endif
