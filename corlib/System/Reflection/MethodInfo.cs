// Lamella managed corlib (from scratch). -- System.Reflection.MethodInfo
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public class MethodInfo : MethodBase
    {
        protected MethodInfo() { }

        public System.Type ReturnType
        {
            [Lamella.Runtime.RuntimeProvided] get { return null; }
        }

        public ParameterInfo ReturnParameter
        {
            get { return new ParameterInfo(this, -1, ReturnType, null); }
        }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary>Whether two references are to the same method, or both are null.</summary>
        public static bool operator ==(MethodInfo left, MethodInfo right) { return Same(left, right); }

        /// <summary>Whether two references are to different methods, or one of them is null.</summary>
        public static bool operator !=(MethodInfo left, MethodInfo right) { return !Same(left, right); }
#endif
    }
}
#endif
