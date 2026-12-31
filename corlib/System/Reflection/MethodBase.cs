// Lamella managed corlib (from scratch). -- System.Reflection.MethodBase
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class MethodBase : MemberInfo
    {
        protected MethodBase() { }

        public object Invoke(object obj, object[] parameters)
        {
            if (IsOpen)
            {
                throw new InvalidOperationException(
                    "Late bound operations cannot be performed on types or methods for which ContainsGenericParameters is true.");
            }
            if (!IsStatic)
            {
                if ((object)obj == null)
                {
                    throw new TargetException("Non-static method requires a target.");
                }
                Type declaring = DeclaringType;
                if ((object)declaring != null && !declaring.IsInstanceOfType(obj))
                {
                    throw new TargetException(
                        "Object does not match target type.");
                }
            }
            RequireArguments(parameters);
            try { return InvokeCore(obj, parameters); }
            catch (Exception thrown) { throw new TargetInvocationException(thrown); }
        }

        internal void RequireArguments(object[] parameters)
        {
            int supplied = parameters == null ? 0 : parameters.Length;
            if (supplied != GetParameterCount())
            {
                throw new TargetParameterCountException(
                    "Number of parameters specified does not match the expected number.");
            }
            int misfit = FirstMisfit(parameters);
            if (misfit >= 0)
            {
                throw new ArgumentException(
                    "Object of type '" + parameters[misfit].GetType().ToString()
                    + "' cannot be converted to type '" + GetParameterType(misfit).ToString() + "'.");
            }
        }

        [Lamella.Runtime.RuntimeProvided] private int FirstMisfit(object[] parameters) { return -1; }

        [Lamella.Runtime.RuntimeProvided] private object InvokeCore(object obj, object[] parameters) { return null; }

        public ParameterInfo[] GetParameters()
        {
            int count = GetParameterCount();
            ParameterInfo[] result = new ParameterInfo[count];
            for (int i = 0; i < count; i++)
            {
                result[i] = new ParameterInfo(this, i, GetParameterType(i), GetParameterName(i));
            }
            return result;
        }

        [Lamella.Runtime.RuntimeProvided] internal int GetParameterCount() { return 0; }
        [Lamella.Runtime.RuntimeProvided] internal Type GetParameterType(int index) { return null; }
        [Lamella.Runtime.RuntimeProvided] internal string GetParameterName(int index) { return null; }

        // The signature gives the type a name even when it has no Type object.
        // The return type has position -1, as in ReturnParameter.
        [Lamella.Runtime.RuntimeProvided] internal string SignatureTypeName(int position) { return null; }

        [Lamella.Runtime.RuntimeProvided] internal bool ParametersAre(Type[] types) { return false; }

        [Lamella.Runtime.RuntimeProvided] internal MemberInfo GetParameterRow(int position) { return null; }

        internal bool IsOpen { [Lamella.Runtime.RuntimeProvided] get { return false; } }

        public bool IsPublic { [Lamella.Runtime.RuntimeProvided] get { return false; } }

        public bool IsStatic { [Lamella.Runtime.RuntimeProvided] get { return false; } }

        public bool IsFinal { [Lamella.Runtime.RuntimeProvided] get { return false; } }

        public bool IsVirtual { [Lamella.Runtime.RuntimeProvided] get { return false; } }

        public bool IsAbstract { [Lamella.Runtime.RuntimeProvided] get { return false; } }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Whether two references are to the same method or constructor, or both are null.</summary>
        public static bool operator ==(MethodBase left, MethodBase right) { return Same(left, right); }

        /// <summary>Whether two references are to different methods or constructors, or one of them is null.</summary>
        public static bool operator !=(MethodBase left, MethodBase right) { return !Same(left, right); }
#endif
    }
}
#endif
