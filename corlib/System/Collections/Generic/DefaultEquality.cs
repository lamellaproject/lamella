// Lamella managed corlib (from scratch). -- System.Collections.Generic.DefaultEquality<T>
#if LAMELLA_SURFACE_NETFX_2_0
namespace System.Collections.Generic
{
    // EqualityComparer<T>.Default uses the contract of T. A derived instance can
    // implement another interface without changing how a collection compares T.
    // Null references compare equal only to each other (ECMA-334 7th ed. §12.12.7).
    internal sealed class DefaultEquality<T>
    {
        private DefaultEquality()
        {
        }

        internal static bool AreEqual(T x, T y)
        {
            object left = x;
            object right = y;
            if (left == null) return right == null;
            if (right == null) return false;
            IEquatable<T> equatable = left as IEquatable<T>;
            if (equatable != null && typeof(IEquatable<T>).IsAssignableFrom(typeof(T)))
            {
                return equatable.Equals(y);
            }
            return left.Equals(right);
        }
    }
}
#endif
