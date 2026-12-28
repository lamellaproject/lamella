// Lamella managed corlib (from scratch). -- System.Math
namespace System
{
#if LAMELLA_SURFACE_NETFX_2_0
    public static class Math
#else
    public sealed class Math
#endif
    {
#if !LAMELLA_SURFACE_NETFX_2_0
        private Math() { }
#endif

#if LAMELLA_SURFACE_FLOAT
        public const double PI = 3.14159265358979323846;
        public const double E = 2.7182818284590452354;
#endif

        public static int Max(int a, int b) { return a >= b ? a : b; }
        public static int Min(int a, int b) { return a <= b ? a : b; }

        public static int Abs(int value)
        {
            if (value == Int32.MinValue) throw new OverflowException("Negating the minimum value of a twos complement number is invalid.");
            return value < 0 ? -value : value;
        }

        public static int Sign(int value) { return value > 0 ? 1 : (value < 0 ? -1 : 0); }

        public static long Max(long a, long b) { return a >= b ? a : b; }
        public static long Min(long a, long b) { return a <= b ? a : b; }

        public static long Abs(long value)
        {
            if (value == Int64.MinValue) throw new OverflowException("Negating the minimum value of a twos complement number is invalid.");
            return value < 0 ? -value : value;
        }

        public static int Sign(long value) { return value > 0 ? 1 : (value < 0 ? -1 : 0); }

        public static sbyte Max(sbyte val1, sbyte val2) { return val1 >= val2 ? val1 : val2; }
        public static sbyte Min(sbyte val1, sbyte val2) { return val1 <= val2 ? val1 : val2; }
        public static byte Max(byte val1, byte val2) { return val1 >= val2 ? val1 : val2; }
        public static byte Min(byte val1, byte val2) { return val1 <= val2 ? val1 : val2; }
        public static short Max(short val1, short val2) { return val1 >= val2 ? val1 : val2; }
        public static short Min(short val1, short val2) { return val1 <= val2 ? val1 : val2; }
        public static ushort Max(ushort val1, ushort val2) { return val1 >= val2 ? val1 : val2; }
        public static ushort Min(ushort val1, ushort val2) { return val1 <= val2 ? val1 : val2; }
        public static uint Max(uint val1, uint val2) { return val1 >= val2 ? val1 : val2; }
        public static uint Min(uint val1, uint val2) { return val1 <= val2 ? val1 : val2; }
        public static ulong Max(ulong val1, ulong val2) { return val1 >= val2 ? val1 : val2; }
        public static ulong Min(ulong val1, ulong val2) { return val1 <= val2 ? val1 : val2; }

        public static sbyte Abs(sbyte value)
        {
            if (value == SByte.MinValue) throw new OverflowException("Negating the minimum value of a twos complement number is invalid.");
            return value < 0 ? (sbyte)-value : value;
        }

        public static short Abs(short value)
        {
            if (value == Int16.MinValue) throw new OverflowException("Negating the minimum value of a twos complement number is invalid.");
            return value < 0 ? (short)-value : value;
        }

        public static int Sign(sbyte value) { return value > 0 ? 1 : (value < 0 ? -1 : 0); }
        public static int Sign(short value) { return value > 0 ? 1 : (value < 0 ? -1 : 0); }

        public static long BigMul(int a, int b) { return (long)a * (long)b; }

        public static int DivRem(int a, int b, out int result)
        {
            result = a % b;
            return a / b;
        }

        public static long DivRem(long a, long b, out long result)
        {
            result = a % b;
            return a / b;
        }

#if LAMELLA_SURFACE_FLOAT
        // Max and Min propagate NaN and order negative zero below positive zero.
        [Lamella.Runtime.RuntimeProvided] public static double Abs(double value) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Max(double a, double b) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Min(double a, double b) { return 0; }

        public static int Sign(double value)
        {
            if (value < 0) return -1;
            if (value > 0) return 1;
            if (value == 0) return 0;
            throw new ArithmeticException("Function does not accept floating point Not-a-Number values.");
        }

        [Lamella.Runtime.RuntimeProvided] public static double Floor(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Ceiling(double a) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Round(double a) { return 0; }

        public static float Abs(float value) { return (float)Abs((double)value); }
        public static float Max(float val1, float val2) { return (float)Max((double)val1, (double)val2); }
        public static float Min(float val1, float val2) { return (float)Min((double)val1, (double)val2); }
        public static int Sign(float value) { return Sign((double)value); }

        private const double RoundLimit = 1e16;

        public static double Round(double value, int digits)
        {
            RequireRoundingDigits(digits);
            if (!(Abs(value) < RoundLimit)) return value;
            double power = Power10(digits);
            return Round(value * power) / power;
        }

        private static void RequireRoundingDigits(int digits)
        {
            if (digits < 0 || digits > 15) throw new ArgumentOutOfRangeException("digits", "Rounding digits must be between 0 and 15, inclusive.");
        }

        private static double Power10(int digits)
        {
            switch (digits)
            {
                case 0: return 1e0;
                case 1: return 1e1;
                case 2: return 1e2;
                case 3: return 1e3;
                case 4: return 1e4;
                case 5: return 1e5;
                case 6: return 1e6;
                case 7: return 1e7;
                case 8: return 1e8;
                case 9: return 1e9;
                case 10: return 1e10;
                case 11: return 1e11;
                case 12: return 1e12;
                case 13: return 1e13;
                case 14: return 1e14;
                default: return 1e15;
            }
        }
#if LAMELLA_SURFACE_NETFX_2_0
        [Lamella.Runtime.RuntimeProvided] public static double Truncate(double d) { return 0; }

        /// <summary>Rounds a value to a whole number, settling a value halfway between two whole
        /// numbers as <paramref name="mode"/> says.</summary>
        /// <param name="value">The value to round.</param>
        /// <param name="mode">How to round a value halfway between two whole numbers, or, for a
        /// directed mode, which way to round every value.</param>
        /// <returns>The whole number <paramref name="value"/> rounds to. NaN and the infinities come
        /// back unchanged, and a value that rounds to zero keeps its sign.</returns>
        /// <exception cref="ArgumentException"><paramref name="mode"/> is not a
        /// <see cref="MidpointRounding"/> value.</exception>
        public static double Round(double value, MidpointRounding mode)
        {
            return Round(value, 0, mode);
        }

        /// <summary>Rounds a value to a number of decimal places, settling a value halfway between two
        /// candidates as <paramref name="mode"/> says.</summary>
        /// <param name="value">The value to round.</param>
        /// <param name="digits">How many decimal places to keep, from 0 to 15.</param>
        /// <param name="mode">How to round a value halfway between two candidates, or, for a directed
        /// mode, which way to round every value.</param>
        /// <returns>The value with <paramref name="digits"/> decimal places that
        /// <paramref name="value"/> rounds to. NaN, the infinities and any value of magnitude 1e16 or
        /// more come back unchanged, and a value that rounds to zero keeps its sign.</returns>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="digits"/> is less than 0 or
        /// greater than 15.</exception>
        /// <exception cref="ArgumentException"><paramref name="mode"/> is not a
        /// <see cref="MidpointRounding"/> value.</exception>
        public static double Round(double value, int digits, MidpointRounding mode)
        {
            RequireRoundingDigits(digits);
            RequireMidpointRounding(mode);
            if (!(Abs(value) < RoundLimit)) return value;
            double power = Power10(digits);
            return RoundToWhole(value * power, mode) / power;
        }

        private static void RequireMidpointRounding(MidpointRounding mode)
        {
            if (mode < MidpointRounding.ToEven || mode > LastMidpointRounding)
            {
                throw new ArgumentException("The value '" + Int32.Decimal((int)mode) + "' is not valid for this usage of the type MidpointRounding.", "mode");
            }
        }

#if LAMELLA_SURFACE_NETCORE_3_0
        private const MidpointRounding LastMidpointRounding = MidpointRounding.ToPositiveInfinity;
#else
        private const MidpointRounding LastMidpointRounding = MidpointRounding.AwayFromZero;
#endif

        private static double RoundToWhole(double value, MidpointRounding mode)
        {
            if (mode == MidpointRounding.ToEven) return Round(value);
#if LAMELLA_SURFACE_NETCORE_3_0
            if (mode == MidpointRounding.ToZero) return Truncate(value);
            if (mode == MidpointRounding.ToNegativeInfinity) return Floor(value);
            if (mode == MidpointRounding.ToPositiveInfinity) return Ceiling(value);
#endif
            double whole = Truncate(value);
            if (Abs(value - whole) >= 0.5) whole += value < 0 ? -1.0 : 1.0;
            return whole;
        }
#endif
#endif

#if LAMELLA_SURFACE_DECIMAL
        public static Decimal Abs(Decimal value) { return value.IsNegative ? -value : value; }

        public static int Sign(Decimal value)
        {
            int order = Decimal.Compare(value, Decimal.Zero);
            return order > 0 ? 1 : (order < 0 ? -1 : 0);
        }

        public static Decimal Max(Decimal val1, Decimal val2) { return val1 >= val2 ? val1 : val2; }
        public static Decimal Min(Decimal val1, Decimal val2) { return val1 < val2 ? val1 : val2; }

        public static Decimal Round(Decimal d) { return Decimal.Round(d, 0); }

        public static Decimal Round(Decimal d, int decimals) { return Decimal.Round(d, decimals); }
#if LAMELLA_SURFACE_NETFX_2_0
        public static Decimal Ceiling(Decimal d) { return Decimal.Ceiling(d); }
        public static Decimal Floor(Decimal d) { return Decimal.Floor(d); }
        public static Decimal Truncate(Decimal d) { return Decimal.Truncate(d); }
        public static Decimal Round(Decimal d, MidpointRounding mode) { return Decimal.Round(d, mode); }
        public static Decimal Round(Decimal d, int decimals, MidpointRounding mode) { return Decimal.Round(d, decimals, mode); }
#endif
#endif

#if LAMELLA_SURFACE_MATH_TRANSCENDENTAL
        [Lamella.Runtime.RuntimeProvided] public static double Sqrt(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Pow(double x, double y) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Sin(double a) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Cos(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Tan(double a) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Log(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Log10(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Exp(double d) { return 0; }

        [Lamella.Runtime.RuntimeProvided] public static double Asin(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Acos(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Atan(double d) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Atan2(double y, double x) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Sinh(double value) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Cosh(double value) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Tanh(double value) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double IEEERemainder(double x, double y) { return 0; }
        [Lamella.Runtime.RuntimeProvided] public static double Log(double a, double newBase) { return 0; }
#endif
    }
}
