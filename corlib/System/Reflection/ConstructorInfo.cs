// Lamella managed corlib (from scratch). -- System.Reflection.ConstructorInfo
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class ConstructorInfo : MethodBase
    {
        protected ConstructorInfo() { }

        public static readonly string ConstructorName = ".ctor";
        public static readonly string TypeConstructorName = ".cctor";

        public object Invoke(object[] parameters)
        {
            if (DeclaringType.IsAbstract) throw new MemberAccessException("Cannot create an abstract class.");
            RequireArguments(parameters);
            try { return ConstructCore(parameters); }
            catch (Exception thrown) { throw new TargetInvocationException(thrown); }
        }

        [Lamella.Runtime.RuntimeProvided] private object ConstructCore(object[] parameters) { return null; }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Whether two references are to the same constructor, or both are null.</summary>
        public static bool operator ==(ConstructorInfo left, ConstructorInfo right) { return Same(left, right); }

        /// <summary>Whether two references are to different constructors, or one of them is null.</summary>
        public static bool operator !=(ConstructorInfo left, ConstructorInfo right) { return !Same(left, right); }
#endif
    }
}
#endif
