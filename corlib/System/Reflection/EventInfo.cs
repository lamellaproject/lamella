// Lamella managed corlib (from scratch). -- System.Reflection.EventInfo
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class EventInfo : MemberInfo
    {
        private string _name;
        private MethodInfo _add;
        private MethodInfo _remove;
        private Type _declaringType;

        internal EventInfo(MethodInfo add, MethodInfo remove)
        {
            MethodInfo accessor = (object)add != null ? add : remove;
            _name = accessor.Name.Substring((object)add != null ? 4 : 7);
            _add = add;
            _remove = remove;
            _declaringType = accessor.DeclaringType;
        }

        public override string Name { get { return _name; } }
        public override Type DeclaringType { get { return _declaringType; } }

        public Type EventHandlerType
        {
            get
            {
                if ((object)_add == null) return null;
                ParameterInfo[] parameters = _add.GetParameters();
                return parameters.Length > 0 ? parameters[0].ParameterType : null;
            }
        }

        public MethodInfo GetAddMethod() { return PropertyInfo.PublicOne(_add); }
        public MethodInfo GetRemoveMethod() { return PropertyInfo.PublicOne(_remove); }

        public void AddEventHandler(object target, Delegate handler)
        {
            if ((object)_add == null) throw new InvalidOperationException("The event has no add accessor.");
            _add.Invoke(target, new object[] { handler });
        }

        public void RemoveEventHandler(object target, Delegate handler)
        {
            if ((object)_remove == null) throw new InvalidOperationException("The event has no remove accessor.");
            _remove.Invoke(target, new object[] { handler });
        }

        public override object[] GetCustomAttributes(bool inherit)
        {
            MemberInfo row = _declaringType.GetEventRow(_name);
            if ((object)row == null) return new object[0];
            return row.GetCustomAttributes(false);
        }

        public override object[] GetCustomAttributes(Type attributeType, bool inherit)
        {
            return AttributesForStatics(attributeType, false);
        }

        public override bool IsDefined(Type attributeType, bool inherit)
        {
            return IsDefinedForStatics(attributeType, false);
        }

        internal override object[] AttributesForStatics(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            MemberInfo row = _declaringType.GetEventRow(_name);
            if ((object)row == null) return NoAttributes(attributeType);
            return row.GetCustomAttributes(attributeType, inherit);
        }

        internal override bool IsDefinedForStatics(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            MemberInfo row = _declaringType.GetEventRow(_name);
            return (object)row != null && row.IsDefined(attributeType, inherit);
        }
    }
}
#endif
