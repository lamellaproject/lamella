// Lamella managed corlib (from scratch). -- System.Reflection.Assembly
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class Assembly : ICustomAttributeProvider
    {
        protected Assembly() { }

        public virtual object[] GetCustomAttributes(bool inherit) { throw new NotImplementedException(); }

        public virtual object[] GetCustomAttributes(Type attributeType, bool inherit) { throw new NotImplementedException(); }

        public virtual bool IsDefined(Type attributeType, bool inherit) { throw new NotImplementedException(); }

        public virtual System.Type GetType(string name) { throw new NotImplementedException(); }

        public virtual string FullName
        {
            get { throw new NotImplementedException(); }
        }

        public virtual MethodInfo EntryPoint
        {
            get { throw new NotImplementedException(); }
        }

        public virtual System.Type[] GetTypes() { throw new NotImplementedException(); }

        public override string ToString()
        {
            string name = FullName;
            if ((object)name == null) return base.ToString();
            return name;
        }

#if LAMELLA_SURFACE_NETFX_4_0
        [Lamella.Runtime.RuntimeProvided] private static bool HandleEquals(Assembly left, Assembly right) { return false; }
        public static bool operator ==(Assembly left, Assembly right) { return HandleEquals(left, right); }

        public static bool operator !=(Assembly left, Assembly right) { return !HandleEquals(left, right); }
#endif
    }
}
#endif
