// Lamella managed corlib (from scratch). -- System.Type
namespace System
{
    public abstract class Type : System.Reflection.MemberInfo
    {
        protected Type() { }

        public static readonly char Delimiter = '.';
        public static readonly Type[] EmptyTypes = new Type[0];


#if LAMELLA_SURFACE_REFLECTION
        public abstract string Namespace { get; }

        public abstract System.Reflection.Assembly Assembly { get; }

        public abstract System.Reflection.Module Module { get; }

        public bool IsAbstract
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public bool IsPublic
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public bool IsNotPublic
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public abstract string AssemblyQualifiedName { get; }

        [Lamella.Runtime.RuntimeProvided] public System.Reflection.FieldInfo GetField(string name) { return null; }

        [Lamella.Runtime.RuntimeProvided] public System.Reflection.MethodInfo GetMethod(string name) { return null; }

        public abstract System.Reflection.FieldInfo[] GetFields(System.Reflection.BindingFlags bindingAttr);

        public abstract System.Reflection.MethodInfo[] GetMethods(System.Reflection.BindingFlags bindingAttr);

        [Lamella.Runtime.RuntimeProvided] public System.Reflection.ConstructorInfo GetConstructor(Type[] types) { return null; }

        public System.Reflection.FieldInfo[] GetFields()
        {
            return GetFields(
                System.Reflection.BindingFlags.Public
                | System.Reflection.BindingFlags.Instance
                | System.Reflection.BindingFlags.Static);
        }

        public System.Reflection.MethodInfo[] GetMethods()
        {
            return GetMethods(
                System.Reflection.BindingFlags.Public
                | System.Reflection.BindingFlags.Instance
                | System.Reflection.BindingFlags.Static);
        }

        public abstract System.Reflection.FieldInfo GetField(string name, System.Reflection.BindingFlags bindingAttr);

        public System.Reflection.MethodInfo GetMethod(string name, System.Reflection.BindingFlags bindingAttr)
        {
            System.Reflection.MethodInfo[] methods = GetMethods(bindingAttr);
            for (int i = 0; i < methods.Length; i++)
            {
                if (methods[i].Name == name) return methods[i];
            }
            return null;
        }

        public System.Reflection.MethodInfo GetMethod(string name, Type[] types)
        {
            if (types == null) return null;
            System.Reflection.MethodInfo[] methods = GetMethods(
                System.Reflection.BindingFlags.Public
                | System.Reflection.BindingFlags.Instance
                | System.Reflection.BindingFlags.Static);
            for (int i = 0; i < methods.Length; i++)
            {
                if (methods[i].Name != name) continue;
                System.Reflection.ParameterInfo[] parameters = methods[i].GetParameters();
                if (parameters.Length != types.Length) continue;
                bool matched = true;
                for (int j = 0; j < parameters.Length; j++)
                {
                    if (parameters[j].ParameterType != types[j]) { matched = false; break; }
                }
                if (matched) return methods[i];
            }
            return null;
        }

        [Lamella.Runtime.RuntimeProvided] internal System.Reflection.MemberInfo GetPropertyRow(string name) { return null; }
        [Lamella.Runtime.RuntimeProvided] internal System.Reflection.MemberInfo GetEventRow(string name) { return null; }

        public System.Reflection.PropertyInfo GetProperty(string name)
        {
            System.Reflection.MethodInfo getter = GetMethod("get_" + name);
            System.Reflection.MethodInfo setter = GetMethod("set_" + name);
            if ((object)getter == null && (object)setter == null) return null;
            Type propertyType = (object)getter != null ? getter.ReturnType : null;
            return new System.Reflection.PropertyInfo(name, getter, setter, propertyType, this);
        }

        public System.Reflection.PropertyInfo[] GetProperties()
        {
            System.Reflection.MethodInfo[] methods = GetMethods(
                System.Reflection.BindingFlags.Public
                | System.Reflection.BindingFlags.Instance
                | System.Reflection.BindingFlags.Static);
            string[] names = new string[methods.Length];
            int count = 0;
            for (int i = 0; i < methods.Length; i++)
            {
                string methodName = methods[i].Name;
                string propertyName = null;
                if (methodName.Length > 4 && (methodName.StartsWith("get_") || methodName.StartsWith("set_")))
                {
                    propertyName = methodName.Substring(4);
                }
                if (propertyName == null) continue;
                bool seen = false;
                for (int j = 0; j < count; j++) { if (names[j] == propertyName) { seen = true; break; } }
                if (!seen) { names[count] = propertyName; count = count + 1; }
            }
            System.Reflection.PropertyInfo[] result = new System.Reflection.PropertyInfo[count];
            for (int i = 0; i < count; i++) result[i] = GetProperty(names[i]);
            return result;
        }

        public System.Reflection.EventInfo GetEvent(string name)
        {
            System.Reflection.MethodInfo add = GetMethod("add_" + name);
            System.Reflection.MethodInfo remove = GetMethod("remove_" + name);
            if ((object)add == null && (object)remove == null) return null;
            Type declaringType = (object)add != null ? add.DeclaringType : remove.DeclaringType;
            return new System.Reflection.EventInfo(name, add, remove, declaringType);
        }

        public virtual System.Reflection.EventInfo[] GetEvents()
        {
            System.Reflection.MethodInfo[] methods = GetMethods(
                System.Reflection.BindingFlags.Public
                | System.Reflection.BindingFlags.Instance
                | System.Reflection.BindingFlags.Static);
            string[] names = new string[methods.Length];
            int count = 0;
            for (int i = 0; i < methods.Length; i++)
            {
                string methodName = methods[i].Name;
                string eventName = null;
                if (methodName.Length > 4 && methodName.StartsWith("add_")) eventName = methodName.Substring(4);
                else if (methodName.Length > 7 && methodName.StartsWith("remove_")) eventName = methodName.Substring(7);
                if (eventName == null) continue;
                bool seen = false;
                for (int j = 0; j < count; j++) { if (names[j] == eventName) { seen = true; break; } }
                if (!seen) { names[count] = eventName; count = count + 1; }
            }
            System.Reflection.EventInfo[] result = new System.Reflection.EventInfo[count];
            for (int i = 0; i < count; i++) result[i] = GetEvent(names[i]);
            return result;
        }

#endif



        public bool IsPointer
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public abstract Type GetElementType();

        public virtual int GetArrayRank()
        {
            throw new NotSupportedException("Derived classes must provide an implementation.");
        }

        public virtual bool IsAssignableFrom(Type c)
        {
            if ((object)c == null) return false;
            if (this == c) return true;
            if (c.IsSubclassOf(this)) return true;
            if (IsInterface) throw new NotSupportedException("Derived classes must provide an implementation.");
            return false;
        }

        public virtual bool IsInstanceOfType(object o)
        {
            if ((object)o == null) return false;
            return IsAssignableFrom(o.GetType());
        }

        public abstract string FullName { get; }

        public virtual bool IsEnum
        {
            get { return IsSubclassOf(typeof(Enum)); }
        }

        public bool IsValueType
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public bool IsClass
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public bool IsInterface
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public bool IsArray
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public abstract Type BaseType { get; }

#if LAMELLA_SURFACE_NETFX_2_0
        public virtual bool IsGenericType
        {
            get { return false; }
        }

        public virtual bool IsGenericTypeDefinition
        {
            get { return false; }
        }

        public virtual bool ContainsGenericParameters
        {
            get
            {
                Type element = GetElementType();
                if ((object)element != null) return element.ContainsGenericParameters;
                if (!IsGenericType) return false;
                throw new NotSupportedException("Derived classes must provide an implementation.");
            }
        }
#endif

        public virtual bool IsSubclassOf(Type c)
        {
            Type p = this;
            if (p == c) return false;
            while ((object)p != null)
            {
                if (p == c) return true;
                p = p.BaseType;
            }
            return false;
        }

#if LAMELLA_SURFACE_REFLECTION
        public override string ToString() { return "Type: " + Name; }
#else
        public override string ToString() { return base.ToString(); }
#endif

        [Lamella.Runtime.RuntimeProvided] public static Type GetTypeFromHandle(RuntimeTypeHandle handle) { return null; }

        [Lamella.Runtime.RuntimeProvided] internal static bool HandleEquals(Type left, Type right) { return false; }
        public static bool operator ==(Type left, Type right) { return HandleEquals(left, right); }

        public static bool operator !=(Type left, Type right) { return !HandleEquals(left, right); }
    }
}
