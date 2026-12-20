// Lamella managed corlib (from scratch). -- System.Runtime.InteropServices.FieldOffsetAttribute
namespace System.Runtime.InteropServices
{
    /// <summary>Says where a field stands in a class or a structure whose layout is <see cref="LayoutKind.Explicit"/>.</summary>
    [AttributeUsage(AttributeTargets.Field, Inherited = false)]
    public sealed class FieldOffsetAttribute : Attribute
    {
        private readonly int _value;

        /// <summary>The field begins <paramref name="offset"/> bytes after the start of its type.</summary>
        public FieldOffsetAttribute(int offset) { _value = offset; }

        /// <summary>How many bytes after the start of its type the field begins.</summary>
        public int Value { get { return _value; } }
    }
}
