// Lamella managed corlib (from scratch). -- System.NotFiniteNumberException
#if LAMELLA_SURFACE_FLOAT
namespace System
{
    public class NotFiniteNumberException : ArithmeticException
    {
        private double _offendingNumber;

        public NotFiniteNumberException() : base() { }
        public NotFiniteNumberException(double offendingNumber) : base() { _offendingNumber = offendingNumber; }
        public NotFiniteNumberException(string message) : base(message) { }
        public NotFiniteNumberException(string message, double offendingNumber) : base(message) { _offendingNumber = offendingNumber; }
#if LAMELLA_SURFACE_NETFX_2_0
        public NotFiniteNumberException(string message, Exception innerException) : base(message, innerException) { }
#endif
        public NotFiniteNumberException(string message, double offendingNumber, Exception innerException) : base(message, innerException) { _offendingNumber = offendingNumber; }

        public double OffendingNumber { get { return _offendingNumber; } }
    }
}
#endif
