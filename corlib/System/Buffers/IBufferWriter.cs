#if LAMELLA_SURFACE_NETCORE_2_1
namespace System.Buffers
{
    /// <summary>Provides writable space and accepts a count of the elements placed in it.</summary>
    /// <typeparam name="T">The element type of the output.</typeparam>
    public interface IBufferWriter<T>
    {
        /// <summary>Commits the written elements. Request a new view before writing again.</summary>
        /// <param name="count">The number of elements written at the start of the last view.</param>
        /// <exception cref="InvalidOperationException">The count exceeds the available space.</exception>
        void Advance(int count);

        /// <summary>Gets a writable memory region for the next part of the output.</summary>
        /// <param name="sizeHint">The minimum element count, or zero for any nonempty region.</param>
        /// <returns>Space to write into before calling <see cref="Advance"/>.</returns>
        Memory<T> GetMemory(int sizeHint = 0);

        /// <summary>Gets a writable span for the next part of the output.</summary>
        /// <param name="sizeHint">The minimum element count, or zero for any nonempty span.</param>
        /// <returns>Space to write into before calling <see cref="Advance"/>.</returns>
        Span<T> GetSpan(int sizeHint = 0);
    }
}
#endif
