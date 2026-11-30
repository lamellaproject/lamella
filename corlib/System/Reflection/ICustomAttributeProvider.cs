// Lamella managed corlib (from scratch). -- System.Reflection.ICustomAttributeProvider
#if LAMELLA_SURFACE_REFLECTION
namespace System.Reflection
{
    public interface ICustomAttributeProvider
    {
        object[] GetCustomAttributes(bool inherit);
        object[] GetCustomAttributes(Type attributeType, bool inherit);
        bool IsDefined(Type attributeType, bool inherit);
    }
}
#endif
