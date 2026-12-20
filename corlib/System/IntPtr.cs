// Lamella managed corlib (from scratch). -- System.IntPtr / System.UIntPtr
namespace System
{
    public struct IntPtr
    {
        public static readonly IntPtr Zero = FromRawValue(0L);

        public static int Size { [Lamella.Runtime.RuntimeProvided] get { return 0; } }

        /// <summary>The value as an <see cref="int"/>.</summary>
        /// <exception cref="OverflowException">The value does not fit in 32 bits.</exception>
        public int ToInt32() { return checked((int)ToRawValue(this)); }

        /// <summary>The value as a <see cref="long"/>.</summary>
        public long ToInt64() { return ToRawValue(this); }

        /// <summary>The value as a pointer.</summary>
        public unsafe void* ToPointer() { return (void*)ToRawValue(this); }

        public IntPtr(int value) { this = FromRawValue(value); }

        /// <summary>The native integer <paramref name="value"/>.</summary>
        /// <exception cref="OverflowException">A native integer has 32 bits here, and the value does not fit.</exception>
        public IntPtr(long value) { this = FromRawValue(Fit(value)); }

        /// <summary>The native integer that the pointer <paramref name="value"/> is.</summary>
        public unsafe IntPtr(void* value) { this = FromRawValue((long)value); }

        private static long Fit(long value) { return Size == 4 ? checked((int)value) : value; }

        public override bool Equals(object obj)
        {
            if (obj is IntPtr) return ToRawValue(this) == ToRawValue((IntPtr)obj);
            return false;
        }

        public override int GetHashCode()
        {
            long raw = ToRawValue(this);
            return unchecked((int)raw) ^ (int)(raw >> 32);
        }

        public static bool operator ==(IntPtr value1, IntPtr value2) { return ToRawValue(value1) == ToRawValue(value2); }
        public static bool operator !=(IntPtr value1, IntPtr value2) { return ToRawValue(value1) != ToRawValue(value2); }

        public static explicit operator IntPtr(int value) { return FromRawValue(value); }
        public static explicit operator IntPtr(long value) { return FromRawValue(Fit(value)); }
        public static unsafe explicit operator IntPtr(void* value) { return FromRawValue((long)value); }
        public static explicit operator int(IntPtr value) { return value.ToInt32(); }
        public static explicit operator long(IntPtr value) { return value.ToInt64(); }
        public static unsafe explicit operator void*(IntPtr value) { return value.ToPointer(); }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary><paramref name="pointer"/> moved <paramref name="offset"/> bytes on. Past the largest value the result
        /// goes round to the smallest.</summary>
        public static IntPtr Add(IntPtr pointer, int offset) { return FromRawValue(unchecked(ToRawValue(pointer) + offset)); }

        /// <summary><paramref name="pointer"/> moved <paramref name="offset"/> bytes back. Past the smallest value the result
        /// goes round to the largest.</summary>
        public static IntPtr Subtract(IntPtr pointer, int offset) { return FromRawValue(unchecked(ToRawValue(pointer) - offset)); }

        public static IntPtr operator +(IntPtr pointer, int offset) { return Add(pointer, offset); }
        public static IntPtr operator -(IntPtr pointer, int offset) { return Subtract(pointer, offset); }
#endif

#if LAMELLA_SURFACE_NET_5_0
        /// <summary>The largest native integer: 2^63 - 1 where <see cref="Size"/> is 8, and 2^31 - 1 where it is 4.</summary>
        public static IntPtr MaxValue { get { return FromRawValue(Size == 4 ? int.MaxValue : long.MaxValue); } }

        /// <summary>The smallest native integer: -2^63 where <see cref="Size"/> is 8, and -2^31 where it is 4.</summary>
        public static IntPtr MinValue { get { return FromRawValue(Size == 4 ? int.MinValue : long.MinValue); } }
#endif

        public override string ToString() { return ToRawValue(this).ToString(); }

        [Lamella.Runtime.RuntimeProvided] internal static IntPtr FromRawValue(long value) { return new IntPtr(); }
        [Lamella.Runtime.RuntimeProvided] internal static long ToRawValue(IntPtr value) { return 0; }
    }

    public struct UIntPtr
    {
        public static readonly UIntPtr Zero = FromRawValue(0);

        public static int Size { [Lamella.Runtime.RuntimeProvided] get { return 0; } }

        /// <summary>The value as a <see cref="uint"/>.</summary>
        /// <exception cref="OverflowException">The value does not fit in 32 bits.</exception>
        public uint ToUInt32() { return checked((uint)ToRawValue(this)); }

        /// <summary>The value as a <see cref="ulong"/>.</summary>
        public ulong ToUInt64() { return ToRawValue(this); }

        /// <summary>The value as a pointer.</summary>
        public unsafe void* ToPointer() { return (void*)ToRawValue(this); }

        public UIntPtr(uint value) { this = FromRawValue(value); }

        /// <summary>The native integer <paramref name="value"/>.</summary>
        /// <exception cref="OverflowException">A native integer has 32 bits here, and the value does not fit.</exception>
        public UIntPtr(ulong value) { this = FromRawValue(Fit(value)); }

        /// <summary>The native integer that the pointer <paramref name="value"/> is.</summary>
        public unsafe UIntPtr(void* value) { this = FromRawValue((ulong)value); }

        private static ulong Fit(ulong value) { return Size == 4 ? checked((uint)value) : value; }

        public override bool Equals(object obj)
        {
            if (obj is UIntPtr) return ToRawValue(this) == ToRawValue((UIntPtr)obj);
            return false;
        }

        public override int GetHashCode()
        {
            ulong raw = ToRawValue(this);
            return unchecked((int)raw) ^ (int)(raw >> 32);
        }

        public static bool operator ==(UIntPtr value1, UIntPtr value2) { return ToRawValue(value1) == ToRawValue(value2); }
        public static bool operator !=(UIntPtr value1, UIntPtr value2) { return ToRawValue(value1) != ToRawValue(value2); }

        public static explicit operator UIntPtr(uint value) { return FromRawValue(value); }
        public static explicit operator UIntPtr(ulong value) { return FromRawValue(Fit(value)); }
        public static unsafe explicit operator UIntPtr(void* value) { return FromRawValue((ulong)value); }
        public static explicit operator uint(UIntPtr value) { return value.ToUInt32(); }
        public static explicit operator ulong(UIntPtr value) { return value.ToUInt64(); }
        public static unsafe explicit operator void*(UIntPtr value) { return value.ToPointer(); }

#if LAMELLA_SURFACE_NETFX_4_0
        /// <summary><paramref name="pointer"/> moved <paramref name="offset"/> bytes on. Past the largest value the result
        /// goes round to zero.</summary>
        public static UIntPtr Add(UIntPtr pointer, int offset) { return FromRawValue(unchecked(ToRawValue(pointer) + (ulong)offset)); }

        /// <summary><paramref name="pointer"/> moved <paramref name="offset"/> bytes back. Past zero the result goes round to
        /// the largest value.</summary>
        public static UIntPtr Subtract(UIntPtr pointer, int offset) { return FromRawValue(unchecked(ToRawValue(pointer) - (ulong)offset)); }

        public static UIntPtr operator +(UIntPtr pointer, int offset) { return Add(pointer, offset); }
        public static UIntPtr operator -(UIntPtr pointer, int offset) { return Subtract(pointer, offset); }
#endif

#if LAMELLA_SURFACE_NET_5_0
        /// <summary>The largest native integer without a sign: 2^64 - 1 where <see cref="Size"/> is 8, and 2^32 - 1 where it
        /// is 4.</summary>
        public static UIntPtr MaxValue { get { return FromRawValue(Size == 4 ? uint.MaxValue : ulong.MaxValue); } }

        /// <summary>Zero, the smallest native integer without a sign.</summary>
        public static UIntPtr MinValue { get { return Zero; } }
#endif

        public override string ToString() { return ToRawValue(this).ToString(); }

        [Lamella.Runtime.RuntimeProvided] internal static UIntPtr FromRawValue(ulong value) { return new UIntPtr(); }
        [Lamella.Runtime.RuntimeProvided] internal static ulong ToRawValue(UIntPtr value) { return 0; }
    }
}
