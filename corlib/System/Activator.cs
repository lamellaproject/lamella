// Lamella managed corlib (from scratch). -- System.Activator
#if LAMELLA_SURFACE_REFLECTION
namespace System
{
#if LAMELLA_SURFACE_NETCORE_2_0
    public static class Activator
#else
    public sealed class Activator
#endif
    {
#if !LAMELLA_SURFACE_NETCORE_2_0
        private Activator() { }
#endif

        /// <summary>Makes an instance of <paramref name="type"/> by running its public parameterless
        /// constructor. An instance of a value type is its zero.</summary>
        /// <param name="type">The type to make an instance of.</param>
        /// <returns>The new instance.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="type"/> is null.</exception>
        public static object CreateInstance(Type type)
        {
            if ((object)type == null) throw new ArgumentNullException("type");
            return CreateInstanceCore(type);
        }

        [Lamella.Runtime.RuntimeProvided] private static object CreateInstanceCore(Type type) { return null; }

    }
}
#endif
