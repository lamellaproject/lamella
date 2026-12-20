// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.UnsafeValueTypeAttribute
#if LAMELLA_SURFACE_NETFX_2_0
namespace System.Runtime.CompilerServices
{
    /// <summary>Marks a struct that holds an unmanaged buffer whose end nothing checks. A compiler puts it on the struct it
    /// makes for a fixed-size buffer.</summary>
    [AttributeUsage(AttributeTargets.Struct)]
    public sealed class UnsafeValueTypeAttribute : Attribute
    {
    }
}
#endif
