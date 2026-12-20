// Lamella managed corlib (from scratch). -- System.Reflection.RuntimeAssembly
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    internal sealed class RuntimeAssembly : Assembly
    {
        private RuntimeAssembly() { }

        public override object[] GetCustomAttributes(bool inherit) { return GetCustomAttributesCore(inherit); }

        public override object[] GetCustomAttributes(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            return GetCustomAttributesCore(attributeType, inherit);
        }

        public override bool IsDefined(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            return IsDefinedCore(attributeType, inherit);
        }

        [Lamella.Runtime.RuntimeProvided] private object[] GetCustomAttributesCore(bool inherit) { return null; }
        [Lamella.Runtime.RuntimeProvided] private object[] GetCustomAttributesCore(Type attributeType, bool inherit) { return null; }
        [Lamella.Runtime.RuntimeProvided] private bool IsDefinedCore(Type attributeType, bool inherit) { return false; }

        public override System.Type GetType(string name)
        {
            if ((object)name == null) throw new ArgumentNullException("name");
            if (name.Length == 0) throw new ArgumentException("The value cannot be an empty string.", "name");
            return GetTypeCore(name);
        }

        [Lamella.Runtime.RuntimeProvided] private System.Type GetTypeCore(string name) { return null; }

        public override string FullName
        {
            get { return GetFullNameCore(); }
        }

        [Lamella.Runtime.RuntimeProvided] private string GetFullNameCore() { return null; }

        public override MethodInfo EntryPoint
        {
            get { return GetEntryPointCore(); }
        }

        [Lamella.Runtime.RuntimeProvided] private MethodInfo GetEntryPointCore() { return null; }

        public override System.Type[] GetTypes() { return GetTypesCore(); }

        [Lamella.Runtime.RuntimeProvided] private System.Type[] GetTypesCore() { return null; }
    }
}
#endif
