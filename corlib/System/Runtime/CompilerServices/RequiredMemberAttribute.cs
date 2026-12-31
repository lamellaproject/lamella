// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.RequiredMemberAttribute
#if LAMELLA_SURFACE_NET_7_0
namespace System.Runtime.CompilerServices
{
    [System.AttributeUsage(System.AttributeTargets.Class | System.AttributeTargets.Struct | System.AttributeTargets.Field | System.AttributeTargets.Property, AllowMultiple = false, Inherited = false)]
    public sealed class RequiredMemberAttribute : System.Attribute
    {
        public RequiredMemberAttribute() { }
    }
}
#endif
