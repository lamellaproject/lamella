// Lamella managed corlib (from scratch). -- System.Reflection.FieldInfo
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class FieldInfo : MemberInfo
    {
        protected FieldInfo() { }

        public System.Type FieldType
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public object GetValue(object obj)
        {
            RequireTarget(obj);
            try { return GetValueCore(obj); }
            catch (TypeInitializationException thrown) { throw new TargetInvocationException(thrown); }
        }

        public void SetValue(object obj, object value)
        {
            RequireTarget(obj);
            try { SetValueCore(obj, value); }
            catch (TypeInitializationException thrown) { throw new TargetInvocationException(thrown); }
        }

        private void RequireTarget(object obj)
        {
            if (IsStatic) return;
            if ((object)obj == null)
            {
                throw new TargetException("Non-static field requires a target.");
            }
            Type declaring = DeclaringType;
            if ((object)declaring != null && !declaring.IsInstanceOfType(obj))
            {
                throw new ArgumentException(
                    "Field '" + Name + "' defined on type '" + declaring.ToString()
                    + "' is not a field on the target object which is of type '" + obj.GetType().ToString() + "'.");
            }
        }

        [Lamella.Runtime.RuntimeProvided] private object GetValueCore(object obj) { return null; }

        [Lamella.Runtime.RuntimeProvided] private void SetValueCore(object obj, object value) { }

        public bool IsLiteral
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

        public bool IsStatic
        {
            [Lamella.Runtime.RuntimeProvided] get { return false; }
        }

#if LAMELLA_SURFACE_NETFX_2_0
        [Lamella.Runtime.RuntimeProvided] public object GetRawConstantValue() { return null; }
#endif

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Whether two references are to the same field, or both are null.</summary>
        public static bool operator ==(FieldInfo left, FieldInfo right) { return Same(left, right); }

        /// <summary>Whether two references are to different fields, or one of them is null.</summary>
        public static bool operator !=(FieldInfo left, FieldInfo right) { return !Same(left, right); }
#endif
    }
}
#endif
