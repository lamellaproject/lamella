// Lamella managed corlib (from scratch). -- System.Diagnostics.CodeAnalysis.SetsRequiredMembersAttribute
#if LAMELLA_SURFACE_NET_7_0
namespace System.Diagnostics.CodeAnalysis
{
    [System.AttributeUsage(System.AttributeTargets.Constructor, AllowMultiple = false, Inherited = false)]
    public sealed class SetsRequiredMembersAttribute : System.Attribute
    {
        public SetsRequiredMembersAttribute() { }
    }
}
#endif
