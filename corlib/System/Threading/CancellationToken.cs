#if LAMELLA_SURFACE_NETFX_4_0
namespace System.Threading
{
    /// <summary>Indicates whether an operation has been asked to stop.</summary>
    public struct CancellationToken : IEquatable<CancellationToken>
    {
        // A token constructed from a Boolean has a fixed state. All such tokens
        // with the same state compare equal, including the zero-initialized value
        // of ECMA-335 I.12.6.8.
        private readonly bool _canceled;

        /// <summary>Creates a token whose cancellation state cannot change.</summary>
        /// <param name="canceled">Whether cancellation has already been requested.</param>
        public CancellationToken(bool canceled) { _canceled = canceled; }

        /// <summary>A token that cannot be canceled.</summary>
        public static CancellationToken None { get { return new CancellationToken(); } }

        /// <summary>Whether this token can signal cancellation.</summary>
        public bool CanBeCanceled { get { return _canceled; } }

        /// <summary>Whether cancellation has been requested.</summary>
        public bool IsCancellationRequested { get { return _canceled; } }

        /// <summary>Whether both tokens represent the same cancellation request.</summary>
        public bool Equals(CancellationToken other) { return _canceled == other._canceled; }

        /// <summary>Whether the object is an equal cancellation token.</summary>
        public override bool Equals(object other)
        {
            return other is CancellationToken && Equals((CancellationToken)other);
        }

        /// <summary>Returns a hash code for this token.</summary>
        public override int GetHashCode() { return _canceled ? 1 : 0; }

        /// <summary>Whether the tokens are equal.</summary>
        public static bool operator ==(CancellationToken left, CancellationToken right)
        {
            return left.Equals(right);
        }

        /// <summary>Whether the tokens differ.</summary>
        public static bool operator !=(CancellationToken left, CancellationToken right)
        {
            return !left.Equals(right);
        }
    }
}
#endif
