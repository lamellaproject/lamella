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
        private Type _askedOf;

        internal EventInfo(Type askedOf, MethodInfo add, MethodInfo remove)
        {
            _askedOf = askedOf;
            MethodInfo accessor = (object)add != null ? add : remove;
            _name = accessor.Name.Substring((object)add != null ? 4 : 7);
            _add = add;
            _remove = remove;
            _declaringType = accessor.DeclaringType;
        }

        public override string Name { get { return _name; } }
        public override Type DeclaringType { get { return _declaringType; } }

        public override string ToString()
        {
            MethodInfo accessor = (object)_add != null ? _add : _remove;
            return accessor.SignatureTypeName(0) + " " + _name;
        }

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

        /// <summary>Whether <paramref name="obj"/> is the same event, found through the same type.</summary>
        /// <param name="obj">The object to compare with this event.</param>
        /// <returns>True when both are one event of one type.</returns>
        public override bool Equals(object obj)
        {
            EventInfo other = obj as EventInfo;
            return (object)other != null && (object)_add == (object)other._add && (object)_remove == (object)other._remove
                && _askedOf.Equals(other._askedOf);
        }

        /// <summary>A hash code for the event, equal for equal events.</summary>
        /// <returns>The hash code.</returns>
        public override int GetHashCode() { return _name.GetHashCode(); }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Whether two references are to the same event, or both are null.</summary>
        public static bool operator ==(EventInfo left, EventInfo right) { return Same(left, right); }

        /// <summary>Whether two references are to different events, or one of them is null.</summary>
        public static bool operator !=(EventInfo left, EventInfo right) { return !Same(left, right); }
#endif
    }
}
#endif
