// Lamella managed corlib (from scratch). -- System.Enum
namespace System
{
    public abstract class Enum : ValueType, IComparable, IFormattable
    {
        /// <summary>Compares the underlying values of two members of the same enum type (ECMA-335 6th ed
        /// IV.5.3).</summary>
        public int CompareTo(object target)
        {
            if (target == null) return 1;
            Type enumType = GetType();
            Type targetType = target.GetType();
            if (enumType != targetType)
            {
                string targetName = targetType.ToString();
                string enumName = enumType.ToString();
                if (targetName == null || enumName == null) throw new NotSupportedException();
                throw new ArgumentException("Object must be the same type as the enum. The type passed in was '"
                    + targetName + "'; the enum type was '" + enumName + "'.");
            }

            // A boxed enum unboxes to its underlying integer type (ECMA-335 6th ed III.4.33,
            // I.8.7). A type test on the box sees the enum type itself, even when the
            // corresponding unbox succeeds (III.4.6).
            object value = this;
            try { return ((int)value).CompareTo((int)target); } catch (InvalidCastException) { }
            try { return (byte)value - (byte)target; } catch (InvalidCastException) { }
            try { return (sbyte)value - (sbyte)target; } catch (InvalidCastException) { }
            try { return (short)value - (short)target; } catch (InvalidCastException) { }
            try { return (ushort)value - (ushort)target; } catch (InvalidCastException) { }
            try { return ((uint)value).CompareTo((uint)target); } catch (InvalidCastException) { }
            try { return ((long)value).CompareTo((long)target); } catch (InvalidCastException) { }
            try { return ((ulong)value).CompareTo((ulong)target); } catch (InvalidCastException) { }
            throw new NotSupportedException();
        }

        /// <summary>Tests whether an object has the same enum type and value (ECMA-335 6th ed
        /// IV.5.3).</summary>
        public override bool Equals(object obj)
        {
            return obj != null && GetType() == obj.GetType() && CompareTo(obj) == 0;
        }

        /// <summary>Returns the hash code of the underlying integer, as .NET does; the library leaves
        /// the algorithm to the implementation (ECMA-335 6th ed IV.5.3).</summary>
        public override int GetHashCode()
        {
            object value = this;
            try { return (int)value; } catch (InvalidCastException) { }
            try { return (byte)value; } catch (InvalidCastException) { }
            try { return (sbyte)value; } catch (InvalidCastException) { }
            try { return (short)value; } catch (InvalidCastException) { }
            try { return (ushort)value; } catch (InvalidCastException) { }
            try { return unchecked((int)(uint)value); } catch (InvalidCastException) { }
            try { return ((long)value).GetHashCode(); } catch (InvalidCastException) { }
            try { return ((ulong)value).GetHashCode(); } catch (InvalidCastException) { }
            throw new NotSupportedException();
        }

        /// <summary>Formats this value with <paramref name="format"/>. The provider is not used.</summary>
        /// <param name="format">"G", "D", "X" or "F", or null or empty for "G".</param>
        /// <param name="provider">Not used.</param>
        /// <returns>The text.</returns>
        [Obsolete("The provider argument is not used. Use ToString(String) instead.")]
        public string ToString(string format, IFormatProvider provider)
        {
            bool general = (object)format == null || format.Length == 0;
            if (!general)
            {
                char specifier = format.Length == 1 ? format[0] : ' ';
                general = specifier == 'G' || specifier == 'g';
                if (!general && specifier != 'X' && specifier != 'x' && specifier != 'F' && specifier != 'f' && specifier != 'D' && specifier != 'd')
                {
                    throw new FormatException("Format string can be only \"G\", \"g\", \"X\", \"x\", \"F\", \"f\", \"D\" or \"d\".");
                }
            }
            string text = ToString(format);
            if ((object)text != null) { return text; }
            if (general) { return ToString(); }
            throw new NotSupportedException("This format of an enum is not available on this tier.");
        }

        /// <summary>Formats this value in the general format. The provider is not used.</summary>
        /// <param name="provider">Not used.</param>
        /// <returns>The text.</returns>
        [Obsolete("The provider argument is not used. Use ToString() instead.")]
        public string ToString(IFormatProvider provider)
        {
            return ToString();
        }

#if LAMELLA_SURFACE_NETFX_4_0
        [Lamella.Runtime.RuntimeProvided] public bool HasFlag(Enum flag) { return false; }
#endif
        [Lamella.Runtime.RuntimeProvided] public string ToString(string format) { return null; }

        [Lamella.Runtime.RuntimeProvided] public static object Parse(Type enumType, string value) { return null; }
        [Lamella.Runtime.RuntimeProvided] public static bool IsDefined(Type enumType, object value) { return false; }
        [Lamella.Runtime.RuntimeProvided] public static string GetName(Type enumType, object value) { return null; }
        [Lamella.Runtime.RuntimeProvided] public static string[] GetNames(Type enumType) { return null; }
        [Lamella.Runtime.RuntimeProvided] public static Array GetValues(Type enumType) { return null; }
        [Lamella.Runtime.RuntimeProvided] public static string Format(Type enumType, object value, string format) { return null; }


        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, sbyte value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, short value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, int value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, byte value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, ushort value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, uint value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, long value)
        {
            return Box(CheckEnumType(enumType), value);
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>, keeping only the bits that fit the enum's underlying
        /// type, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, ulong value)
        {
            return Box(CheckEnumType(enumType), unchecked((long)value));
        }

        /// <summary>Returns the value of the enum type <paramref name="enumType"/> whose underlying
        /// value is <paramref name="value"/>: a boxed value of any integral type, a char (its code), a
        /// bool (1 or 0) or a value of any enum (its underlying value). Only the bits that fit the
        /// enum's underlying type are kept, as a cast keeps them.</summary>
        /// <param name="enumType">The enum type.</param>
        /// <param name="value">The underlying value, boxed.</param>
        /// <returns>The enum value, boxed.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="value"/> is null, or
        /// <paramref name="enumType"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="value"/> is of another kind, or
        /// <paramref name="enumType"/> is not an enum type.</exception>
        public static object ToObject(Type enumType, object value)
        {
            if (value == null) throw new ArgumentNullException("value");
            long underlying;
            if (value is int) underlying = (int)value;
            else if (value is sbyte) underlying = (sbyte)value;
            else if (value is short) underlying = (short)value;
            else if (value is long) underlying = (long)value;
            else if (value is uint) underlying = (uint)value;
            else if (value is byte) underlying = (byte)value;
            else if (value is ushort) underlying = (ushort)value;
            else if (value is ulong) underlying = unchecked((long)(ulong)value);
            else if (value is char) underlying = (char)value;
            else if (value is bool) underlying = (bool)value ? 1 : 0;
            else if (value is Enum) underlying = UnderlyingValue(value);
            else throw new ArgumentException("The value passed in must be an enum base or an underlying type for an enum, such as an Int32.", "value");
            return Box(CheckEnumType(enumType), underlying);
        }

        private static Type CheckEnumType(Type enumType)
        {
            if ((object)enumType == null) throw new ArgumentNullException("enumType");
            if (!enumType.IsEnum) throw new ArgumentException("Type provided must be an Enum.", "enumType");
            return enumType;
        }

        private static long UnderlyingValue(object value)
        {
            try { return (int)value; } catch (InvalidCastException) { }
            try { return (byte)value; } catch (InvalidCastException) { }
            try { return (sbyte)value; } catch (InvalidCastException) { }
            try { return (short)value; } catch (InvalidCastException) { }
            try { return (ushort)value; } catch (InvalidCastException) { }
            try { return (uint)value; } catch (InvalidCastException) { }
            try { return (long)value; } catch (InvalidCastException) { }
            try { return unchecked((long)(ulong)value); } catch (InvalidCastException) { }
            throw new NotSupportedException();
        }

        private static object Box(Type enumType, long value)
        {
            object boxed = ToObjectCore(enumType, value);
            if (boxed == null) throw new NotSupportedException("Enum.ToObject is not available on this tier.");
            return boxed;
        }

        [Lamella.Runtime.RuntimeProvided] private static object ToObjectCore(Type enumType, long value) { return null; }
    }
}
