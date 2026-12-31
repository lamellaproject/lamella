// Lamella managed corlib (from scratch). -- System.Reflection.ParameterInfo
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class ParameterInfo : ICustomAttributeProvider
    {
        private MethodBase _member;
        private int _position;
        private Type _parameterType;
        private string _name;

        internal ParameterInfo(MethodBase member, int position, Type parameterType, string name)
        {
            _member = member;
            _position = position;
            _parameterType = parameterType;
            _name = name;
        }

        public int Position { get { return _position; } }
        public Type ParameterType { get { return _parameterType; } }
        public string Name { get { return _name; } }

        public override string ToString()
        {
            string type = _member.SignatureTypeName(_position);
            return _position < 0 ? type : type + " " + _name;
        }
        public MemberInfo Member { get { return _member; } }

        public virtual object[] GetCustomAttributes(bool inherit)
        {
            if ((object)_member == null) return new object[0];
            return _member.GetParameterRow(_position).GetCustomAttributes(false);
        }

        public virtual object[] GetCustomAttributes(Type attributeType, bool inherit)
        {
            return AttributesForStatics(attributeType, false);
        }

        public virtual bool IsDefined(Type attributeType, bool inherit)
        {
            return IsDefinedForStatics(attributeType, false);
        }

        internal object[] AttributesForStatics(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            if ((object)_member == null) return MemberInfo.NoAttributes(attributeType);
            return _member.GetParameterRow(_position).GetCustomAttributes(attributeType, inherit);
        }

        internal bool IsDefinedForStatics(Type attributeType, bool inherit)
        {
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            return (object)_member != null && _member.GetParameterRow(_position).IsDefined(attributeType, inherit);
        }
    }
}
#endif
