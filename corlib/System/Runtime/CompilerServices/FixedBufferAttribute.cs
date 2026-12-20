// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.FixedBufferAttribute
#if LAMELLA_SURFACE_NETFX_2_0
namespace System.Runtime.CompilerServices
{
    /// <summary>Marks a field that a compiler made for a fixed-size buffer, <c>fixed byte data[8];</c>, with the buffer's
    /// element type and length.</summary>
    [AttributeUsage(AttributeTargets.Field, Inherited = false)]
    public sealed class FixedBufferAttribute : Attribute
    {
        private readonly Type _elementType;
        private readonly int _length;

        /// <summary>A buffer of <paramref name="length"/> elements of <paramref name="elementType"/>.</summary>
        public FixedBufferAttribute(Type elementType, int length)
        {
            _elementType = elementType;
            _length = length;
        }

        /// <summary>The type of the buffer's elements.</summary>
        public Type ElementType { get { return _elementType; } }

        /// <summary>How many elements the buffer has.</summary>
        public int Length { get { return _length; } }
    }
}
#endif
