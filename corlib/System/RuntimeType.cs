// Lamella managed corlib (from scratch). -- System.RuntimeType
namespace System
{
    internal sealed class RuntimeType : Type, ICloneable
    {
        private RuntimeType() { }

        public object Clone() { return this; }

#if LAMELLA_SURFACE_REFLECTION
        public override string Namespace
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public override System.Reflection.Assembly Assembly
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public override System.Reflection.Module Module
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public override string AssemblyQualifiedName
        {
            get
            {
                string full = FullName;
                if ((object)full == null) return null;
                System.Reflection.Assembly owner = Assembly;
                if ((object)owner == null) return full;
                return full + ", " + owner.FullName;
            }
        }

        [Lamella.Runtime.RuntimeProvided] public override System.Reflection.FieldInfo[] GetFields(System.Reflection.BindingFlags bindingAttr) { return null; }

        [Lamella.Runtime.RuntimeProvided] public override System.Reflection.MethodInfo[] GetMethods(System.Reflection.BindingFlags bindingAttr) { return null; }

        [Lamella.Runtime.RuntimeProvided] private System.Reflection.FieldInfo[] FieldsNamed(System.Reflection.BindingFlags bindingAttr, string name) { return null; }

        [Lamella.Runtime.RuntimeProvided] internal override System.Reflection.MethodInfo[] MethodsNamed(System.Reflection.BindingFlags bindingAttr, string name) { return null; }

        public override System.Reflection.FieldInfo GetField(string name, System.Reflection.BindingFlags bindingAttr)
        {
            if (name == null) throw new ArgumentNullException("name");
            System.Reflection.FieldInfo[] found = FieldsNamed(bindingAttr, name);
            return found.Length == 0 ? null : found[0];
        }
#endif

        [Lamella.Runtime.RuntimeProvided] public override Type GetElementType() { return null; }

        // The interpreter reads the array signature. Compiled array calls read
        // the descriptor and use this body for the exception on other types.
        public override int GetArrayRank()
        {
            if (!IsArray) throw new ArgumentException("The current Type is not an array.");
            return 1;
        }

        [Lamella.Runtime.RuntimeProvided] public override bool IsAssignableFrom(Type c) { return false; }

        public override string FullName
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }


        public override Type BaseType
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        [Lamella.Runtime.RuntimeProvided] public override string ToString() { return null; }

#if LAMELLA_SURFACE_NETFX_2_0
        public override bool IsGenericType
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public override bool IsGenericTypeDefinition
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public override bool ContainsGenericParameters
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }
#endif

        public override bool IsSubclassOf(Type c)
        {
            if ((object)c == null) throw new ArgumentNullException("c");
            if (HandleEquals(this, c)) return false;
            Type walk = BaseType;
            while ((object)walk != null)
            {
                if (HandleEquals(walk, c)) return true;
                walk = walk.BaseType;
            }
            return HandleEquals(c, typeof(object));
        }
    }
}
