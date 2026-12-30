// Lamella managed corlib (from scratch). -- System.Collections.Generic.IList<T>
#if LAMELLA_SURFACE_NETFX_2_0
namespace System.Collections.Generic
{
    /// <summary>A collection whose elements can be read and replaced by position.</summary>
    /// <typeparam name="T">The element type.</typeparam>
    public interface IList<T> : ICollection<T>
    {
        /// <summary>The element at the given zero-based position.</summary>
        T this[int index] { get; set; }

        /// <summary>Returns the first position of the item, or -1 if it is absent.</summary>
        int IndexOf(T item);

        /// <summary>Inserts an item at the given position.</summary>
        void Insert(int index, T item);

        /// <summary>Removes the item at the given position.</summary>
        void RemoveAt(int index);
    }
}
#endif
