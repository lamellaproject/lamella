// Lamella managed corlib (from scratch). -- System.Runtime.InteropServices.StructLayoutAttribute
namespace System.Runtime.InteropServices
{
    /// <summary>Says how the fields of a class or a structure are laid out in memory.</summary>
    [AttributeUsage(AttributeTargets.Class | AttributeTargets.Struct, Inherited = false)]
    public sealed class StructLayoutAttribute : Attribute
    {
        private readonly LayoutKind _value;

        /// <summary>The largest number of bytes any field is aligned to, or 0 for each field's own alignment.</summary>
        public int Pack;

        /// <summary>The size of the type in bytes when its fields end before it, or 0 for the size the fields need.</summary>
        public int Size;

        /// <summary>The form that text takes when it is passed to unmanaged code.</summary>
        public CharSet CharSet;

        /// <summary>The layout <paramref name="layoutKind"/>.</summary>
        public StructLayoutAttribute(LayoutKind layoutKind) { _value = layoutKind; }

        /// <summary>The layout whose number is <paramref name="layoutKind"/>.</summary>
        public StructLayoutAttribute(short layoutKind) { _value = (LayoutKind)layoutKind; }

        /// <summary>The layout the attribute names.</summary>
        public LayoutKind Value { get { return _value; } }
    }
}
