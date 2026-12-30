#if LAMELLA_SURFACE_NETCORE_3_0
namespace System.Diagnostics.CodeAnalysis
{
    /// <summary>Marks a parameter that is non-null on a particular Boolean return value.</summary>
    [AttributeUsage(AttributeTargets.Parameter, Inherited = false)]
    public sealed class NotNullWhenAttribute : Attribute
    {
        private readonly bool _returnValue;

        /// <summary>Specifies when the parameter is non-null.</summary>
        /// <param name="returnValue">The method result that guarantees a non-null parameter.</param>
        public NotNullWhenAttribute(bool returnValue)
        {
            _returnValue = returnValue;
        }

        /// <summary>Gets the method result that guarantees a non-null parameter.</summary>
        public bool ReturnValue { get { return _returnValue; } }
    }
}
#endif
