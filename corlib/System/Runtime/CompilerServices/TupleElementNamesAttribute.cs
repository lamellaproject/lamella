// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.TupleElementNamesAttribute
#if LAMELLA_SURFACE_TUPLES
namespace System.Runtime.CompilerServices
{
    /// <summary>Holds the names of a declaration's tuple elements, which a compiler writes where a tuple type with named
    /// elements is part of the declaration's type, and reads from the metadata.</summary>
    [AttributeUsage(AttributeTargets.Class | AttributeTargets.Struct | AttributeTargets.Property | AttributeTargets.Field
        | AttributeTargets.Event | AttributeTargets.Parameter | AttributeTargets.ReturnValue)]
    public sealed class TupleElementNamesAttribute : Attribute
    {
        /// <summary>The names of a declaration's tuple elements, one for each element in the order in which the tuple types
        /// are met, outermost first; null for an element with no name.</summary>
        /// <exception cref="ArgumentNullException"><paramref name="transformNames"/> is null.</exception>
        public TupleElementNamesAttribute(string[] transformNames)
        {
            if (transformNames == null) throw new ArgumentNullException("transformNames");
        }
    }
}
#endif
