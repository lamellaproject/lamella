// Lamella managed corlib (from scratch). -- System.Object
namespace System
{
    public class Object
    {
        public Object() { }
        public virtual bool Equals(object o) { return (object)this == o; }
        [Lamella.Runtime.RuntimeProvided] public virtual int GetHashCode() { return 0; }
        [Lamella.Runtime.RuntimeProvided] public virtual string ToString() { return null; }
        protected virtual void Finalize() { }
        [Lamella.Runtime.RuntimeProvided] public Type GetType() { return null; }

        // A shallow copy: a new object of this object's exact runtime type whose instance fields hold
        // this object's values, a reference field's value being the reference (ECMA-335 6th ed IV.5.3,
        // the BCL's System.Object). Protected and not virtual: a class copies itself with it, as in
        // `return MemberwiseClone();`, and no class overrides it.
        [Lamella.Runtime.RuntimeProvided] protected object MemberwiseClone() { return null; }

        [Lamella.Runtime.RuntimeProvided] public static bool ReferenceEquals(object objA, object objB) { return false; }

        public static bool Equals(object objA, object objB)
        {
            if (objA == null) return objB == null;
            return objA.Equals(objB);
        }
    }
}
