// Lamella managed corlib (from scratch). -- System.Delegate / System.MulticastDelegate
namespace System
{
    public abstract class Delegate : ICloneable
    {
        internal Delegate() { }

        private object _target;

        private IntPtr _methodPtr;

        [Lamella.Runtime.RuntimeProvided] public static Delegate Combine(Delegate a, Delegate b) { return null; }

        [Lamella.Runtime.RuntimeProvided] public static Delegate Remove(Delegate source, Delegate value) { return null; }

        [Lamella.Runtime.RuntimeProvided] public static bool operator ==(Delegate a, Delegate b) { return false; }
        [Lamella.Runtime.RuntimeProvided] public static bool operator !=(Delegate a, Delegate b) { return true; }

        /// <summary>Whether <paramref name="obj"/> is a delegate of the same type with the same targets,
        /// methods and invocation list.</summary>
        /// <param name="obj">The object to compare with this delegate.</param>
        /// <returns>True when the two are equal delegates.</returns>
        [Lamella.Runtime.RuntimeProvided] public override bool Equals(object obj) { return (object)this == obj; }

        /// <summary>A hash code for the delegate, equal for equal delegates.</summary>
        /// <returns>The hash code.</returns>
        [Lamella.Runtime.RuntimeProvided] public override int GetHashCode() { return 0; }

        /// <summary>A shallow copy of the delegate.</summary>
        /// <returns>A new delegate of the same type with the same invocation list.</returns>
        [Lamella.Runtime.RuntimeProvided] public virtual object Clone() { return null; }

        /// <summary>The object whose method the delegate calls, or null when the method is static. A delegate that
        /// calls several methods answers for the last one in its invocation list.</summary>
        public object Target { get { return TargetOf(this); } }

        /// <summary>The entries of the delegate's invocation list, in the order in which it calls them. Each is a
        /// delegate of one method, and the very object that was combined into this one; a delegate that was not
        /// combined is its own only entry.</summary>
        /// <returns>A new array. A change to it does not change the delegate.</returns>
        public Delegate[] GetInvocationList()
        {
            Delegate[] list = new Delegate[Entries(this, null)];
            Entries(this, list);
            return list;
        }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static object TargetOf(Delegate held)
        {
            Delegate[] list = ((MulticastDelegate)held)._invocationList;
            return (list == null) ? held._target : list[list.Length - 1]._target;
        }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        private static int Entries(Delegate held, Delegate[] into)
        {
            Delegate[] list = ((MulticastDelegate)held)._invocationList;
            if (list == null)
            {
                if (into != null) into[0] = held;
                return 1;
            }
            if (into != null)
            {
                for (int i = 0; i < list.Length; i++) into[i] = list[i];
            }
            return list.Length;
        }
    }

    public abstract class MulticastDelegate : Delegate
    {
        internal MulticastDelegate() { }

        internal Delegate[] _invocationList;

        /// <summary>Whether <paramref name="obj"/> is a delegate of exactly this type with the same
        /// invocation list.</summary>
        /// <param name="obj">The object to compare with this delegate.</param>
        /// <returns>True when the two are equal delegates.</returns>
        [Lamella.Runtime.RuntimeProvided] public sealed override bool Equals(object obj) { return (object)this == obj; }

        /// <summary>A hash code for the delegate, equal for equal delegates.</summary>
        /// <returns>The hash code.</returns>
        [Lamella.Runtime.RuntimeProvided] public sealed override int GetHashCode() { return 0; }
    }
}
