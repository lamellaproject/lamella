#if LAMELLA_SURFACE_NET_7_0
namespace System.Diagnostics.CodeAnalysis
{
    /// <summary>Identifies the syntax expected in a string or a sequence of characters.</summary>
    [AttributeUsage(AttributeTargets.Field | AttributeTargets.Property | AttributeTargets.Parameter,
        AllowMultiple = false, Inherited = false)]
    public sealed class StringSyntaxAttribute : Attribute
    {
        private readonly string _syntax;
        private readonly object[] _arguments;

        /// <summary>Identifies a composite format string.</summary>
        public const string CompositeFormat = "CompositeFormat";
        /// <summary>Identifies a date format string.</summary>
        public const string DateOnlyFormat = "DateOnlyFormat";
        /// <summary>Identifies a date and time format string.</summary>
        public const string DateTimeFormat = "DateTimeFormat";
        /// <summary>Identifies an enumeration format string.</summary>
        public const string EnumFormat = "EnumFormat";
        /// <summary>Identifies a globally unique identifier format string.</summary>
        public const string GuidFormat = "GuidFormat";
        /// <summary>Identifies JSON text.</summary>
        public const string Json = "Json";
        /// <summary>Identifies a number format string.</summary>
        public const string NumericFormat = "NumericFormat";
        /// <summary>Identifies a regular expression.</summary>
        public const string Regex = "Regex";
        /// <summary>Identifies a time format string.</summary>
        public const string TimeOnlyFormat = "TimeOnlyFormat";
        /// <summary>Identifies a time interval format string.</summary>
        public const string TimeSpanFormat = "TimeSpanFormat";
        /// <summary>Identifies a uniform resource identifier.</summary>
        public const string Uri = "Uri";
        /// <summary>Identifies XML text.</summary>
        public const string Xml = "Xml";

        /// <summary>Describes a syntax without additional arguments.</summary>
        /// <param name="syntax">The name of the syntax.</param>
        public StringSyntaxAttribute(string syntax)
        {
            _syntax = syntax;
            _arguments = new object[0];
        }

        /// <summary>Describes a syntax with additional arguments for its parser.</summary>
        /// <param name="syntax">The name of the syntax.</param>
        /// <param name="arguments">The arguments that qualify the syntax.</param>
        public StringSyntaxAttribute(string syntax, params object[] arguments)
        {
            _syntax = syntax;
            _arguments = arguments;
        }

        /// <summary>Gets the name of the syntax.</summary>
        public string Syntax { get { return _syntax; } }

        /// <summary>Gets the arguments supplied with the syntax.</summary>
        public object[] Arguments { get { return _arguments; } }
    }
}
#endif
