// Lamella managed corlib (from scratch). -- System.Activator
#if LAMELLA_SURFACE_REFLECTION || LAMELLA_SURFACE_GENERICS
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

#if LAMELLA_SURFACE_REFLECTION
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
#endif

#if LAMELLA_SURFACE_GENERICS
        /// <summary>Makes an instance of <typeparamref name="T"/> by running its public parameterless
        /// constructor. A value type that declares none gives its zero.</summary>
        /// <typeparam name="T">The type to make an instance of.</typeparam>
        /// <returns>The new instance.</returns>
        /// <exception cref="MissingMethodException"><typeparamref name="T"/> is an interface, an abstract class, an
        /// array, or a class with no public parameterless constructor.</exception>
        /// <exception cref="ArgumentException"><typeparamref name="T"/> is a delegate type.</exception>
        /// <exception cref="System.Reflection.TargetInvocationException">The constructor threw an exception. It is
        /// the inner exception of this one.</exception>
        // This body is a placeholder. Running it would return null for a class. The interpreter and
        // the ahead-of-time compiler supply a body for each T. They substitute T's constructor in
        // Construct, return the zero of a value type without a constructor, or use one of the
        // exception templates below.
        [Lamella.Runtime.RuntimeProvided] public static T CreateInstance<T>() { return default(T); }

        private static object Construct()
        {
#if LAMELLA_SURFACE_REFLECTION
            try { return new object(); }
            catch (Exception thrown) { throw new System.Reflection.TargetInvocationException(thrown); }
#else
            return new object();
#endif
        }

        private static object Refuse() { throw new MissingMethodException("T"); }
        private static object RefuseDelegate() { throw new ArgumentException("T"); }
#endif
    }
}
#endif
