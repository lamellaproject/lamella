// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.ExtensionAttribute
// .NET 3.5 brought it. The .NET Micro Framework 4.4 has it too, and that stands at .NET 2.0 otherwise.
#if LAMELLA_SURFACE_NETFX_2_0
namespace System.Runtime.CompilerServices
{
    /// <summary>Marks an extension method, and a class or an assembly that declares extension methods.</summary>
    [System.AttributeUsage(System.AttributeTargets.Method | System.AttributeTargets.Class | System.AttributeTargets.Assembly)]
    public sealed class ExtensionAttribute : System.Attribute
    {
        /// <summary>Initializes the attribute.</summary>
        public ExtensionAttribute()
        {
        }
    }
}
#endif
