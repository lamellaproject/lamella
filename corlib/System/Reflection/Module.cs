// Lamella managed corlib (from scratch). -- System.Reflection.Module
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class Module : ICustomAttributeProvider
    {
        protected Module() { }

        public virtual Assembly Assembly
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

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
    }
}
#endif
