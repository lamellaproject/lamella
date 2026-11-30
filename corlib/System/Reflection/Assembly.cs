// Lamella managed corlib (from scratch). -- System.Reflection.Assembly
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class Assembly : ICustomAttributeProvider
    {
        protected Assembly() { }

        [Lamella.Runtime.RuntimeProvided] public virtual object[] GetCustomAttributes(bool inherit) { return null; }

        public virtual object[] GetCustomAttributes(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            return GetCustomAttributesCore(attributeType, inherit);
        }

        public virtual bool IsDefined(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            return IsDefinedCore(attributeType, inherit);
        }

        [Lamella.Runtime.RuntimeProvided] internal object[] GetCustomAttributesCore(Type attributeType, bool inherit) { return null; }
        [Lamella.Runtime.RuntimeProvided] internal bool IsDefinedCore(Type attributeType, bool inherit) { return false; }

        [Lamella.Runtime.RuntimeProvided] public System.Type GetType(string name) { return null; }

        public string FullName
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public virtual MethodInfo EntryPoint
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        [Lamella.Runtime.RuntimeProvided] public System.Type[] GetTypes() { return null; }

        [Lamella.Runtime.RuntimeProvided] private static bool HandleEquals(Assembly left, Assembly right) { return false; }
        public static bool operator ==(Assembly left, Assembly right) { return HandleEquals(left, right); }

        public static bool operator !=(Assembly left, Assembly right) { return !HandleEquals(left, right); }
    }
}
#endif
