// Lamella managed corlib (from scratch). -- System attribute stubs
namespace System
{
    [Flags]
    public enum AttributeTargets
    {
        Assembly = 0x0001,
        Module = 0x0002,
        Class = 0x0004,
        Struct = 0x0008,
        Enum = 0x0010,
        Constructor = 0x0020,
        Method = 0x0040,
        Property = 0x0080,
        Field = 0x0100,
        Event = 0x0200,
        Interface = 0x0400,
        Parameter = 0x0800,
        Delegate = 0x1000,
        ReturnValue = 0x2000,
#if LAMELLA_SURFACE_NETFX_2_0
        GenericParameter = 0x4000,
        All = 0x7FFF
#else
        All = 0x3FFF
#endif
    }
    [AttributeUsage(AttributeTargets.All, Inherited = true, AllowMultiple = false)]
    public class Attribute
    {
        protected Attribute() { }

#if LAMELLA_SURFACE_REFLECTION
        public static Attribute[] GetCustomAttributes(System.Reflection.MemberInfo element, Type attributeType)
        {
            return GetCustomAttributes(element, attributeType, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.MemberInfo element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return (Attribute[])element.AttributesForStatics(attributeType, inherit);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.MemberInfo element)
        {
            return GetCustomAttributes(element, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.MemberInfo element, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            return (Attribute[])element.AttributesForStatics(typeof(Attribute), inherit);
        }

        public static bool IsDefined(System.Reflection.MemberInfo element, Type attributeType)
        {
            return IsDefined(element, attributeType, true);
        }

        public static bool IsDefined(System.Reflection.MemberInfo element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return element.IsDefinedForStatics(attributeType, inherit);
        }

        public static Attribute GetCustomAttribute(System.Reflection.MemberInfo element, Type attributeType)
        {
            return GetCustomAttribute(element, attributeType, true);
        }

        public static Attribute GetCustomAttribute(System.Reflection.MemberInfo element, Type attributeType, bool inherit)
        {
            return OneAttribute(GetCustomAttributes(element, attributeType, inherit));
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.ParameterInfo element)
        {
            return GetCustomAttributes(element, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.ParameterInfo element, Type attributeType)
        {
            return GetCustomAttributes(element, attributeType, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.ParameterInfo element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return (Attribute[])element.AttributesForStatics(attributeType, inherit);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.ParameterInfo element, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            return (Attribute[])element.AttributesForStatics(typeof(Attribute), inherit);
        }

        public static bool IsDefined(System.Reflection.ParameterInfo element, Type attributeType)
        {
            return IsDefined(element, attributeType, true);
        }

        public static bool IsDefined(System.Reflection.ParameterInfo element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return element.IsDefinedForStatics(attributeType, inherit);
        }

        public static Attribute GetCustomAttribute(System.Reflection.ParameterInfo element, Type attributeType)
        {
            return GetCustomAttribute(element, attributeType, true);
        }

        public static Attribute GetCustomAttribute(System.Reflection.ParameterInfo element, Type attributeType, bool inherit)
        {
            return OneAttribute(GetCustomAttributes(element, attributeType, inherit));
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Assembly element)
        {
            return GetCustomAttributes(element, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Assembly element, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            return (Attribute[])element.GetCustomAttributes(typeof(Attribute), inherit);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Assembly element, Type attributeType)
        {
            return GetCustomAttributes(element, attributeType, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Assembly element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return (Attribute[])element.GetCustomAttributes(attributeType, inherit);
        }

        public static bool IsDefined(System.Reflection.Assembly element, Type attributeType)
        {
            return IsDefined(element, attributeType, false);
        }

        public static bool IsDefined(System.Reflection.Assembly element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return element.IsDefined(attributeType, inherit);
        }

        public static Attribute GetCustomAttribute(System.Reflection.Assembly element, Type attributeType)
        {
            return GetCustomAttribute(element, attributeType, true);
        }

        public static Attribute GetCustomAttribute(System.Reflection.Assembly element, Type attributeType, bool inherit)
        {
            return OneAttribute(GetCustomAttributes(element, attributeType, inherit));
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Module element)
        {
            return GetCustomAttributes(element, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Module element, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            return (Attribute[])element.GetCustomAttributes(typeof(Attribute), inherit);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Module element, Type attributeType)
        {
            return GetCustomAttributes(element, attributeType, true);
        }

        public static Attribute[] GetCustomAttributes(System.Reflection.Module element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return (Attribute[])element.GetCustomAttributes(attributeType, inherit);
        }

        public static bool IsDefined(System.Reflection.Module element, Type attributeType)
        {
            return IsDefined(element, attributeType, false);
        }

        public static bool IsDefined(System.Reflection.Module element, Type attributeType, bool inherit)
        {
            if ((object)element == null) throw new ArgumentNullException("element");
            if ((object)attributeType == null) throw new ArgumentNullException("attributeType");
            RequireAttributeType(attributeType);
            return element.IsDefined(attributeType, inherit);
        }

        public static Attribute GetCustomAttribute(System.Reflection.Module element, Type attributeType)
        {
            return GetCustomAttribute(element, attributeType, true);
        }

        public static Attribute GetCustomAttribute(System.Reflection.Module element, Type attributeType, bool inherit)
        {
            return OneAttribute(GetCustomAttributes(element, attributeType, inherit));
        }

        private static void RequireAttributeType(Type attributeType)
        {
            if (!attributeType.IsSubclassOf(typeof(Attribute)) && attributeType != typeof(Attribute))
            {
                throw new ArgumentException("Type passed in must be derived from System.Attribute or System.Attribute itself.");
            }
        }

        private static Attribute OneAttribute(Attribute[] found)
        {
            if (found.Length == 0) return null;
            if (found.Length == 1) return found[0];
            throw new System.Reflection.AmbiguousMatchException(
                "Multiple custom attributes of the same type '" + found[0].GetType().FullName + "' found.");
        }
#endif
    }
    [AttributeUsage(AttributeTargets.Enum, Inherited = false)]
    public sealed class FlagsAttribute : Attribute { public FlagsAttribute() { } }
    [AttributeUsage(AttributeTargets.Class, Inherited = true)]
    public sealed class AttributeUsageAttribute : Attribute
    {
        private AttributeTargets _validOn;
        private bool _allowMultiple;
        private bool _inherited;
        public AttributeUsageAttribute(AttributeTargets validOn)
        {
            _validOn = validOn;
            _inherited = true;
        }
        public AttributeTargets ValidOn { get { return _validOn; } }
        public bool AllowMultiple { get { return _allowMultiple; } set { _allowMultiple = value; } }
        public bool Inherited { get { return _inherited; } set { _inherited = value; } }
    }
    [AttributeUsage(AttributeTargets.Parameter, Inherited = true)]
    public sealed class ParamArrayAttribute : Attribute { public ParamArrayAttribute() { } }
}
