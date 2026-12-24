// Lamella managed corlib (from scratch). -- System.Reflection.MemberInfo
namespace System.Reflection
{
#if LAMELLA_SURFACE_REFLECTION
    public class MemberInfo : ICustomAttributeProvider
#else
    public class MemberInfo
#endif
    {
        protected MemberInfo() { }

#if LAMELLA_SURFACE_REFLECTION

        public virtual string Name
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public virtual Type DeclaringType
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

        internal virtual object[] AttributesForStatics(Type attributeType, bool inherit)
        {
            return GetCustomAttributes(attributeType, inherit);
        }

        internal virtual bool IsDefinedForStatics(Type attributeType, bool inherit)
        {
            return IsDefined(attributeType, inherit);
        }

        [Lamella.Runtime.RuntimeProvided] internal object[] GetCustomAttributesCore(Type attributeType, bool inherit) { return null; }
        [Lamella.Runtime.RuntimeProvided] internal bool IsDefinedCore(Type attributeType, bool inherit) { return false; }

        internal static object[] NoAttributes(Type attributeType)
        {
            if (attributeType.IsValueType) return new object[0];
            return (object[])Array.CreateInstance(attributeType, 0);
        }

#endif

        internal static bool Same(MemberInfo left, MemberInfo right)
        {
            if ((object)left == (object)right) return true;
            return (object)left != null && (object)right != null && left.Equals(right);
        }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Whether two references are to the same member, or both are null.</summary>
        public static bool operator ==(MemberInfo left, MemberInfo right) { return Same(left, right); }

        /// <summary>Whether two references are to different members, or one of them is null.</summary>
        public static bool operator !=(MemberInfo left, MemberInfo right) { return !Same(left, right); }
#endif
    }
}
