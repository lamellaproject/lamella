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

        // ECMA-335, sixth edition, IV.5.3, System.Type.HasElementType.
        public bool HasElementType
        {
            get { return IsArray || IsPointer; }
        }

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

        private const System.Reflection.BindingFlags DefaultLookup =
            System.Reflection.BindingFlags.Public
            | System.Reflection.BindingFlags.Instance
            | System.Reflection.BindingFlags.Static;

        public System.Reflection.FieldInfo GetField(string name) { return GetField(name, DefaultLookup); }

        public System.Reflection.MethodInfo GetMethod(string name) { return GetMethod(name, DefaultLookup); }

        public abstract System.Reflection.FieldInfo[] GetFields(System.Reflection.BindingFlags bindingAttr);

        public abstract System.Reflection.MethodInfo[] GetMethods(System.Reflection.BindingFlags bindingAttr);

        public System.Reflection.ConstructorInfo GetConstructor(Type[] types)
        {
            RequireTypes(types);
            return GetConstructorCore(types);
        }

        [Lamella.Runtime.RuntimeProvided] private System.Reflection.ConstructorInfo GetConstructorCore(Type[] types) { return null; }

        private static void RequireTypes(Type[] types)
        {
            if (types == null) throw new ArgumentNullException("types");
            for (int i = 0; i < types.Length; i++)
            {
                if ((object)types[i] == null) throw new ArgumentNullException("types");
            }
        }

        public System.Reflection.FieldInfo[] GetFields() { return GetFields(DefaultLookup); }

        public System.Reflection.MethodInfo[] GetMethods() { return GetMethods(DefaultLookup); }

        public abstract System.Reflection.FieldInfo GetField(string name, System.Reflection.BindingFlags bindingAttr);

        public System.Reflection.MethodInfo GetMethod(string name, System.Reflection.BindingFlags bindingAttr)
        {
            if (name == null) throw new ArgumentNullException("name");
            System.Reflection.MethodInfo[] found = MethodsNamed(bindingAttr, name);
            for (int i = 1; i < found.Length; i++)
            {
                if (found[i].DeclaringType == found[0].DeclaringType || !SameParameters(found[0], found[i]))
                    throw new System.Reflection.AmbiguousMatchException();
            }
            return found.Length == 0 ? null : found[0];
        }

        private static bool SameParameters(System.Reflection.MethodInfo left, System.Reflection.MethodInfo right)
        {
            int count = left.GetParameterCount();
            if (right.GetParameterCount() != count) return false;
            for (int i = 0; i < count; i++)
            {
                if (left.GetParameterType(i) != right.GetParameterType(i)) return false;
            }
            return true;
        }

        internal virtual System.Reflection.MethodInfo[] MethodsNamed(System.Reflection.BindingFlags bindingAttr, string name)
        {
            System.Reflection.MethodInfo[] methods = GetMethods(bindingAttr);
            bool ignoreCase = (bindingAttr & System.Reflection.BindingFlags.IgnoreCase) != 0;
            if (ignoreCase) name = name.ToLower();
            System.Reflection.MethodInfo[] named = new System.Reflection.MethodInfo[methods.Length];
            int count = 0;
            for (int i = 0; i < methods.Length; i++)
            {
                string method = methods[i].Name;
                if ((ignoreCase ? method.ToLower() : method) == name) named[count++] = methods[i];
            }
            System.Reflection.MethodInfo[] found = new System.Reflection.MethodInfo[count];
            for (int i = 0; i < count; i++) found[i] = named[i];
            return found;
        }

        public System.Reflection.MethodInfo GetMethod(string name, Type[] types)
        {
            if (name == null) throw new ArgumentNullException("name");
            RequireTypes(types);
            System.Reflection.MethodInfo[] methods = MethodsNamed(DefaultLookup, name);
            for (int i = 0; i < methods.Length; i++)
            {
                if (methods[i].ParametersAre(types)) return methods[i];
            }
            return null;
        }

        [Lamella.Runtime.RuntimeProvided] internal System.Reflection.MemberInfo GetPropertyRow(string name) { return null; }
        [Lamella.Runtime.RuntimeProvided] internal System.Reflection.MemberInfo GetEventRow(string name) { return null; }

        [Lamella.Runtime.RuntimeProvided] private System.Reflection.MethodInfo[] GetAccessorPairs(bool events, string name) { return null; }

        public System.Reflection.PropertyInfo GetProperty(string name)
        {
            if (name == null) throw new ArgumentNullException("name");
            System.Reflection.PropertyInfo[] found = PropertiesOf(this, GetAccessorPairs(false, name));
            if (found.Length > 1) throw new System.Reflection.AmbiguousMatchException();
            return found.Length == 0 ? null : found[0];
        }

        public System.Reflection.PropertyInfo[] GetProperties() { return PropertiesOf(this, GetAccessorPairs(false, null)); }

        private static System.Reflection.PropertyInfo[] PropertiesOf(Type askedOf, System.Reflection.MethodInfo[] accessors)
        {
            System.Reflection.PropertyInfo[] result = new System.Reflection.PropertyInfo[accessors.Length / 2];
            for (int i = 0; i < result.Length; i++)
                result[i] = new System.Reflection.PropertyInfo(askedOf, accessors[2 * i], accessors[2 * i + 1]);
            return result;
        }

        public System.Reflection.EventInfo GetEvent(string name)
        {
            if (name == null) throw new ArgumentNullException("name");
            System.Reflection.EventInfo[] found = EventsOf(this, GetAccessorPairs(true, name));
            return found.Length == 0 ? null : found[0];
        }

        public virtual System.Reflection.EventInfo[] GetEvents() { return EventsOf(this, GetAccessorPairs(true, null)); }

        private static System.Reflection.EventInfo[] EventsOf(Type askedOf, System.Reflection.MethodInfo[] accessors)
        {
            System.Reflection.EventInfo[] result = new System.Reflection.EventInfo[accessors.Length / 2];
            for (int i = 0; i < result.Length; i++)
                result[i] = new System.Reflection.EventInfo(askedOf, accessors[2 * i], accessors[2 * i + 1]);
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

        // Arrays and pointers inherit this answer from their element type.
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
#if LAMELLA_SURFACE_NETFX_4_0
        public static bool operator ==(Type left, Type right) { return HandleEquals(left, right); }

        public static bool operator !=(Type left, Type right) { return !HandleEquals(left, right); }
#endif
    }
}
