// Lamella managed corlib (from scratch). -- System.GC
#if LAMELLA_CSHARP_1_AND_2_RULES
namespace Lamella.Runtime
{
    // The loader reads the edition from the core library even when the program
    // never mentions GC or Decimal. Only the libraries for C# 1 and 2 have one of these.
#if LAMELLA_SURFACE_NETFX_2_0
    internal sealed class CSharp2Rules { }
#else
    internal sealed class CSharp1Rules { }
#endif
}
#endif

#if LAMELLA_SURFACE_GC
namespace System
{
#if LAMELLA_SURFACE_NETFX_2_0
    public static class GC
#else
    public sealed class GC
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private GC() { }
#endif

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        public static void Collect() { }

#if LAMELLA_SURFACE_NETFX_1_1
        public static void Collect(int generation)
        {
            CheckGeneration(generation);
            Collect();
        }

        private static void CheckGeneration(int generation)
        {
            if (generation < 0)
                throw new ArgumentOutOfRangeException("generation", generation, "generation ('" + generation + "') must be a non-negative value.");
        }
#endif

#if LAMELLA_SURFACE_NETFX_3_5
        /// <summary>Collects the generations from 0 to <paramref name="generation"/>.</summary>
        /// <param name="generation">The oldest generation to collect. This collector has one, 0.</param>
        /// <param name="mode">Whether the collection is forced or the collector may choose the moment. This
        /// collector collects at once.</param>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="generation"/> is negative, or
        /// <paramref name="mode"/> is none of the enumeration's values.</exception>
        /// <exception cref="ArgumentException"><paramref name="mode"/> is the aggressive one, and
        /// <paramref name="generation"/> is not the oldest one.</exception>
        public static void Collect(int generation, GCCollectionMode mode)
        {
            CollectAs(generation, mode, true, true);
        }
#endif

#if LAMELLA_SURFACE_NETFX_4_5
        /// <summary>Collects the generations from 0 to <paramref name="generation"/>.</summary>
        /// <param name="generation">The oldest generation to collect. This collector has one, 0.</param>
        /// <param name="mode">Whether the collection is forced or the collector may choose the moment. This
        /// collector collects at once.</param>
        /// <param name="blocking">Whether the call returns only once the collection is over, as it always does
        /// here.</param>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="generation"/> is negative, or
        /// <paramref name="mode"/> is none of the enumeration's values.</exception>
        /// <exception cref="ArgumentException"><paramref name="mode"/> is the aggressive one, and
        /// <paramref name="generation"/> is not the oldest one or <paramref name="blocking"/> is false.</exception>
        public static void Collect(int generation, GCCollectionMode mode, bool blocking)
        {
            CollectAs(generation, mode, blocking, true);
        }
#endif

#if LAMELLA_SURFACE_NETCORE_2_0
        /// <summary>Collects the generations from 0 to <paramref name="generation"/>.</summary>
        /// <param name="generation">The oldest generation to collect. This collector has one, 0.</param>
        /// <param name="mode">Whether the collection is forced or the collector may choose the moment. This
        /// collector collects at once.</param>
        /// <param name="blocking">Whether the call returns only once the collection is over, as it always does
        /// here.</param>
        /// <param name="compacting">Whether the collection moves the survivors together, as it always does
        /// here.</param>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="generation"/> is negative, or
        /// <paramref name="mode"/> is none of the enumeration's values.</exception>
        /// <exception cref="ArgumentException"><paramref name="mode"/> is the aggressive one, and
        /// <paramref name="generation"/> is not the oldest one, or <paramref name="blocking"/> or
        /// <paramref name="compacting"/> is false.</exception>
        public static void Collect(int generation, GCCollectionMode mode, bool blocking, bool compacting)
        {
            CollectAs(generation, mode, blocking, compacting);
        }
#endif

#if LAMELLA_SURFACE_NETFX_3_5
        private static void CollectAs(int generation, GCCollectionMode mode, bool blocking, bool compacting)
        {
            CheckGeneration(generation);
#if LAMELLA_SURFACE_NET_7_0
            if (mode < GCCollectionMode.Default || mode > GCCollectionMode.Aggressive)
                throw new ArgumentOutOfRangeException("mode", "Enum value was out of legal range.");
            if (mode == GCCollectionMode.Aggressive)
            {
                if (generation != MaxGeneration && generation != 2) throw new ArgumentException("AggressiveGC requires setting the generation parameter to MaxGeneration", "generation");
                if (!blocking) throw new ArgumentException("AggressiveGC requires setting the blocking parameter to true.", "blocking");
                if (!compacting) throw new ArgumentException("AggressiveGC requires setting the compacting parameter to true.", "compacting");
            }
#else
            if (mode < GCCollectionMode.Default || mode > GCCollectionMode.Optimized)
                throw new ArgumentOutOfRangeException("mode", "Enum value was out of legal range.");
#endif
            Collect();
        }
#endif

        public static int MaxGeneration { get { return 0; } }

        public static int GetGeneration(object obj) { return 0; }

        public static void KeepAlive(object obj) { }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        public static void SuppressFinalize(object obj) { }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        public static void ReRegisterForFinalize(object obj) { }

        [Lamella.Runtime.RuntimeProvided]
        [Lamella.Runtime.IntendedDefault]
        public static void WaitForPendingFinalizers() { }
    }
}
#endif
