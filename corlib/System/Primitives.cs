// Lamella managed corlib (from scratch). -- System primitive value-type stubs
namespace System
{
    public struct Void { }
    public abstract class ValueType : Object
    {
        // The loader keeps the runtime comparison and hash for plain values. It selects the
        // managed methods below when a field needs its own virtual comparison or hash.
        [Lamella.Runtime.RuntimeProvided] public override bool Equals(object obj) { return false; }
        [Lamella.Runtime.RuntimeProvided] public override int GetHashCode() { return 0; }

        // An object made for this walk marks its end. A null field is a value in the walk.
        [Lamella.Runtime.RuntimeProvided]
        private static object FieldAt(object value, int index, object end) { return end; }

        private bool EqualsFields(object obj)
        {
            if (obj == null || !Type.HandleEquals(GetType(), obj.GetType())) return false;
            object end = new object();
            for (int i = 0; ; i++)
            {
                object left = FieldAt(this, i, end);
                if (left == end) return true;
                object right = FieldAt(obj, i, end);
                if (left == null ? right != null : !left.Equals(right)) return false;
            }
        }

        private int HashFields()
        {
            int hash = 0;
            object end = new object();
            for (int i = 0; ; i++)
            {
                object field = FieldAt(this, i, end);
                if (field == end) return hash;
                hash = unchecked(hash * 31 + (field == null ? 0 : field.GetHashCode()));
            }
        }
    }
}
