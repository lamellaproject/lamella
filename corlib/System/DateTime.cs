// Lamella managed corlib (from scratch). -- System.DateTime
namespace System
{
    public struct DateTime : IComparable, IFormattable
    {
        private const long TicksPerMillisecond = 10000;
        private const long TicksPerSecond = 10000000;
        private const long TicksPerMinute = 600000000;
        private const long TicksPerHour = 36000000000;
        private const long TicksPerDay = 864000000000;

        private static readonly int[] DaysToMonth365 =
            { 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365 };
        private static readonly int[] DaysToMonth366 =
            { 0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335, 366 };

        private long _dateData;

        private const int KindShift = 62;
        private const long TicksMask = 0x3FFFFFFFFFFFFFFF;
        private const long KindBitsMask = 3L << KindShift;
        private const long KindBitsUnspecified = 0L;
        private const long KindBitsUtc = 1L << KindShift;
        private const long KindBitsLocal = 2L << KindShift;

        private const long MinTicks = 0;
        private const long MaxTicks = 3155378975999999999;

        private long InternalTicks { get { return _dateData & TicksMask; } }

        private long InternalKindBits { get { return _dateData & KindBitsMask; } }

        private static long CheckedTicks(long ticks)
        {
            if (ticks < MinTicks || ticks > MaxTicks)
            {
                throw new ArgumentOutOfRangeException("ticks", "Ticks must be between DateTime.MinValue.Ticks and DateTime.MaxValue.Ticks.");
            }
            return ticks;
        }

        // The caller checks the tick range before combining it with the kind bits.
        private static DateTime FromDateData(long dateData)
        {
            DateTime result = new DateTime(0L);
            result._dateData = dateData;
            return result;
        }

        // Preserve the kind when changing the date or time.
        private DateTime WithTicks(long ticks)
        {
            return FromDateData(CheckedTicks(ticks) | InternalKindBits);
        }

        public static readonly DateTime MinValue = new DateTime(0L);
        public static readonly DateTime MaxValue = new DateTime(DateToTicks(9999, 12, 31) + TicksPerDay - 1);

        public DateTime(long ticks) { _dateData = CheckedTicks(ticks); }

        public DateTime(int year, int month, int day)
        {
            _dateData = CheckedTicks(DateToTicks(year, month, day));
        }

        public DateTime(int year, int month, int day, int hour, int minute, int second)
        {
            _dateData = CheckedTicks(DateToTicks(year, month, day) + TimeToTicks(hour, minute, second));
        }

        public DateTime(int year, int month, int day, int hour, int minute, int second, int millisecond)
        {
            if (millisecond < 0 || millisecond > 999)
            {
                throw new ArgumentOutOfRangeException("millisecond");
            }
            _dateData = CheckedTicks(DateToTicks(year, month, day)
                + TimeToTicks(hour, minute, second)
                + (long)millisecond * TicksPerMillisecond);
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public DateTime(long ticks, DateTimeKind kind)
        {
            if (kind < DateTimeKind.Unspecified || kind > DateTimeKind.Local)
            {
                throw new ArgumentException("Invalid DateTimeKind value.", "kind");
            }
            _dateData = CheckedTicks(ticks) | ((long)kind << KindShift);
        }
#endif

        private static void RejectOutsideCalendar(int year, int month)
        {
            if (year < 1 || year > 9999)
            {
                throw new ArgumentOutOfRangeException("year");
            }
            if (month < 1 || month > 12)
            {
                throw new ArgumentOutOfRangeException("month");
            }
        }

        public static bool IsLeapYear(int year)
        {
            if (year < 1 || year > 9999)
            {
                throw new ArgumentOutOfRangeException("year");
            }
            return (year % 4 == 0) && ((year % 100 != 0) || (year % 400 == 0));
        }

        private static long DateToTicks(int year, int month, int day)
        {
            RejectOutsideCalendar(year, month);
            if (day < 1 || day > DaysInMonth(year, month))
            {
                throw new ArgumentOutOfRangeException("day");
            }
            int[] days = IsLeapYear(year) ? DaysToMonth366 : DaysToMonth365;
            int y = year - 1;
            int n = y * 365 + y / 4 - y / 100 + y / 400 + days[month - 1] + day - 1;
            return n * TicksPerDay;
        }

        private static long TimeToTicks(int hour, int minute, int second)
        {
            if (hour < 0 || hour > 23)
            {
                throw new ArgumentOutOfRangeException("hour");
            }
            if (minute < 0 || minute > 59)
            {
                throw new ArgumentOutOfRangeException("minute");
            }
            if (second < 0 || second > 59)
            {
                throw new ArgumentOutOfRangeException("second");
            }
            long totalSeconds = (long)hour * 3600 + (long)minute * 60 + (long)second;
            return totalSeconds * TicksPerSecond;
        }

        public long Ticks { get { return InternalTicks; } }

        private static long NowTicks() { return Lamella.Runtime.Clock.NowTicks(); }

        public static DateTime Now { get { return FromDateData(CheckedTicks(NowTicks()) | KindBitsLocal); } }

        public static DateTime UtcNow { get { return FromDateData(CheckedTicks(NowTicks()) | KindBitsUtc); } }

        public static DateTime Today
        {
            get
            {
                long ticks = CheckedTicks(NowTicks());
                return FromDateData((ticks - (ticks % TicksPerDay)) | KindBitsLocal);
            }
        }

        private int DayNumber { get { return (int)(InternalTicks / TicksPerDay); } }

        private int GetDatePart(int part)
        {
            int n = DayNumber;
            int y400 = n / 146097;
            n -= y400 * 146097;
            int y100 = n / 36524;
            if (y100 == 4) y100 = 3;
            n -= y100 * 36524;
            int y4 = n / 1461;
            n -= y4 * 1461;
            int y1 = n / 365;
            if (y1 == 4) y1 = 3;

            int year = y400 * 400 + y100 * 100 + y4 * 4 + y1 + 1;
            if (part == 0) return year;

            n -= y1 * 365;
            if (part == 3) return n + 1;

            int[] days = (y1 == 3 && (y4 != 24 || y100 == 3)) ? DaysToMonth366 : DaysToMonth365;
            int m = (n >> 5) + 1;
            while (n >= days[m]) m++;
            if (part == 1) return m;

            return n - days[m - 1] + 1;
        }

        public int Year { get { return GetDatePart(0); } }
        public int Month { get { return GetDatePart(1); } }
        public int Day { get { return GetDatePart(2); } }
        public int DayOfYear { get { return GetDatePart(3); } }

        public int Hour { get { return (int)((InternalTicks / TicksPerHour) % 24); } }
        public int Minute { get { return (int)((InternalTicks / TicksPerMinute) % 60); } }
        public int Second { get { return (int)((InternalTicks / TicksPerSecond) % 60); } }
        public int Millisecond { get { return (int)((InternalTicks / TicksPerMillisecond) % 1000); } }

        public DayOfWeek DayOfWeek { get { return (DayOfWeek)((int)((InternalTicks / TicksPerDay + 1) % 7)); } }

        public DateTime Date { get { long ticks = InternalTicks; return WithTicks(ticks - (ticks % TicksPerDay)); } }

        public TimeSpan TimeOfDay { get { return new TimeSpan(InternalTicks % TicksPerDay); } }

        public DateTime Add(TimeSpan value) { return WithTicks(InternalTicks + value.Ticks); }
        public DateTime AddTicks(long value)
        {
            // Check the delta before adding so even a long.MaxValue delta
            // reports the argument of AddTicks without overflowing the sum.
            long ticks = InternalTicks;
            if (value < -ticks || value > MaxTicks - ticks)
            {
                throw new ArgumentOutOfRangeException("value",
                    "The added or subtracted value results in an un-representable DateTime.");
            }
            return FromDateData((ticks + value) | InternalKindBits);
        }
        public TimeSpan Subtract(DateTime value) { return new TimeSpan(InternalTicks - value.InternalTicks); }
        public DateTime Subtract(TimeSpan value) { return WithTicks(InternalTicks - value.Ticks); }

#if LAMELLA_SURFACE_FLOAT
        // Keep whole units in integer ticks. Scaling the whole double first
        // can round a fractional tick across a day boundary. Both casts
        // truncate toward zero (ECMA-334 7th ed. §10.3.2).
        private DateTime AddUnits(double value, long ticksPerUnit, double maxUnits)
        {
            if (value < -maxUnits || value > maxUnits)
            {
                throw new ArgumentOutOfRangeException("value", "Value to add was out of range.");
            }
            if (Double.IsNaN(value)) return this;
            long whole = (long)value;
            double fraction = value - whole;
            return AddTicks(whole * ticksPerUnit + (long)(fraction * ticksPerUnit));
        }

        public DateTime AddDays(double value) { return AddUnits(value, TicksPerDay, MaxTicks / TicksPerDay); }
        public DateTime AddHours(double value) { return AddUnits(value, TicksPerHour, MaxTicks / TicksPerHour); }
        public DateTime AddMinutes(double value) { return AddUnits(value, TicksPerMinute, MaxTicks / TicksPerMinute); }
        public DateTime AddSeconds(double value) { return AddUnits(value, TicksPerSecond, MaxTicks / TicksPerSecond); }
        public DateTime AddMilliseconds(double value) { return AddUnits(value, TicksPerMillisecond, MaxTicks / TicksPerMillisecond); }
#endif

        public DateTime AddMonths(int months)
        {
            if (months < -120000 || months > 120000)
            {
                throw new ArgumentOutOfRangeException("months");
            }
            int y = GetDatePart(0);
            int m = GetDatePart(1);
            int d = GetDatePart(2);
            int i = m - 1 + months;
            if (i >= 0)
            {
                m = i % 12 + 1;
                y = y + i / 12;
            }
            else
            {
                m = 12 + (i + 1) % 12;
                y = y + (i - 11) / 12;
            }
            int daysInMonth = DaysInMonth(y, m);
            if (d > daysInMonth) d = daysInMonth;
            return WithTicks(DateToTicks(y, m, d) + (InternalTicks % TicksPerDay));
        }

        public DateTime AddYears(int value)
        {
            if (value < -10000 || value > 10000)
            {
                throw new ArgumentOutOfRangeException("value");
            }
            return AddMonths(value * 12);
        }

        public static int DaysInMonth(int year, int month)
        {
            RejectOutsideCalendar(year, month);
            int[] days = IsLeapYear(year) ? DaysToMonth366 : DaysToMonth365;
            return days[month] - days[month - 1];
        }

        public int CompareTo(DateTime value)
        {
            if (InternalTicks < value.InternalTicks) return -1;
            if (InternalTicks > value.InternalTicks) return 1;
            return 0;
        }

        public int CompareTo(object obj)
        {
            if (obj == null) return 1;
            if (!(obj is DateTime)) throw new ArgumentException("Object must be of type DateTime.");
            return CompareTo((DateTime)obj);
        }

        public bool Equals(DateTime value) { return InternalTicks == value.InternalTicks; }

        public override bool Equals(object obj)
        {
            if (!(obj is DateTime)) return false;
            return InternalTicks == ((DateTime)obj).InternalTicks;
        }

        public override int GetHashCode()
        {
            long ticks = InternalTicks;
            return (int)ticks ^ (int)(ticks >> 32);
        }

        public static int Compare(DateTime t1, DateTime t2)
        {
            if (t1.InternalTicks < t2.InternalTicks) return -1;
            if (t1.InternalTicks > t2.InternalTicks) return 1;
            return 0;
        }

        public static bool Equals(DateTime t1, DateTime t2)
        {
            return t1.InternalTicks == t2.InternalTicks;
        }

        public DateTime ToLocalTime()
        {
            if (InternalKindBits == KindBitsLocal) return this;
            return FromDateData(InternalTicks | KindBitsLocal);
        }

        public DateTime ToUniversalTime()
        {
            if (InternalKindBits == KindBitsUtc) return this;
            return FromDateData(InternalTicks | KindBitsUtc);
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public DateTimeKind Kind { get { return (DateTimeKind)(int)((_dateData >> KindShift) & 3L); } }

        public static DateTime SpecifyKind(DateTime value, DateTimeKind kind)
        {
            return new DateTime(value.InternalTicks, kind);
        }
#endif

        public static bool operator ==(DateTime left, DateTime right) { return left.InternalTicks == right.InternalTicks; }
        public static bool operator !=(DateTime left, DateTime right) { return left.InternalTicks != right.InternalTicks; }
        public static bool operator <(DateTime left, DateTime right) { return left.InternalTicks < right.InternalTicks; }
        public static bool operator >(DateTime left, DateTime right) { return left.InternalTicks > right.InternalTicks; }
        public static bool operator <=(DateTime left, DateTime right) { return left.InternalTicks <= right.InternalTicks; }
        public static bool operator >=(DateTime left, DateTime right) { return left.InternalTicks >= right.InternalTicks; }

        public static DateTime operator +(DateTime d, TimeSpan t) { return d.WithTicks(d.InternalTicks + t.Ticks); }
        public static DateTime operator -(DateTime d, TimeSpan t) { return d.WithTicks(d.InternalTicks - t.Ticks); }
        public static TimeSpan operator -(DateTime left, DateTime right) { return new TimeSpan(left.InternalTicks - right.InternalTicks); }

        // Numeric dates follow the invariant Gregorian calendar. The year may
        // come first, or follow the month and day. A space can separate a date
        // and time. The ISO 8601 'T' separator requires the year first, and a time on
        // the 24-hour clock with an hour of two digits.
        // A time alone uses today's date. There is no time zone conversion.
        public static DateTime Parse(string s)
        {
            if ((object)s == null) throw new ArgumentNullException("s");
            DateTime parsed;
            if (!TryParseCore(s, out parsed))
            {
                throw new FormatException("String was not recognized as a valid DateTime.");
            }
            return parsed;
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public static bool TryParse(string s, out DateTime result)
        {
            return TryParseCore(s, out result);
        }
#endif

        private static bool TryParseCore(string s, out DateTime result)
        {
            result = new DateTime(0L);
            if ((object)s == null) return false;

            int end = s.Length;
            while (end > 0 && Char.IsWhiteSpace(s[end - 1])) end = end - 1;
            int i = 0;
            while (i < end && Char.IsWhiteSpace(s[i])) i = i + 1;
            if (i >= end) return false;

            int firstStart = i;
            int stop = DigitRunEnd(s, i, end);
            if (stop == i) return false;
            int first = DigitValue(s, i, stop);
            int firstLength = stop - i;

            int year = 0;
            int month = 0;
            int day = 0;
            bool haveDate = false;
            bool behindT = false;

            if (stop < end && (s[stop] == '-' || s[stop] == '/'))
            {
                if (firstLength > 4) return false;
                i = stop + 1;
                stop = DigitRunEnd(s, i, end);
                if (stop == i || stop - i > 2) return false;
                int second = DigitValue(s, i, stop);
                if (stop >= end || (s[stop] != '-' && s[stop] != '/')) return false;
                i = stop + 1;
                stop = DigitRunEnd(s, i, end);
                int lastLength = stop - i;
                if (lastLength == 0 || lastLength > 4) return false;
                int last = DigitValue(s, i, stop);

                if (firstLength >= 3)
                {
                    if (lastLength > 2) return false;
                    year = first;
                    month = second;
                    day = last;
                }
                else
                {
                    month = first;
                    day = second;
                    year = last;
                    // The invariant Gregorian calendar's TwoDigitYearMax is
                    // 2049. Expand before checking the number of days in February.
                    if (lastLength <= 2) year += year <= 49 ? 2000 : 1900;
                }
                i = stop;
                haveDate = true;
            }

            long dayTicks;
            if (haveDate)
            {
                if (year < 1 || year > 9999) return false;
                if (month < 1 || month > 12) return false;
                if (day < 1 || day > DaysInMonth(year, month)) return false;
                dayTicks = DateToTicks(year, month, day);
                if (i < end)
                {
                    int join = i;
                    while (i < end && Char.IsWhiteSpace(s[i])) i = i + 1;
                    if (s[i] == 'T' && firstLength >= 3)
                    {
                        behindT = true;
                        i = i + 1;
                        while (i < end && Char.IsWhiteSpace(s[i])) i = i + 1;
                    }
                    else if (i == join) return false;
                    if (i >= end) return false;
                }
            }
            else
            {
                long nowTicks = CheckedTicks(NowTicks());
                dayTicks = nowTicks - (nowTicks % TicksPerDay);
                i = firstStart;
            }

            long timeTicks = 0;
            if (i < end)
            {
                if (!TryReadTime(s, end, i, behindT, out timeTicks)) return false;
            }
            else if (!haveDate)
            {
                return false;
            }

            result = FromDateData((dayTicks + timeTicks) | KindBitsUnspecified);
            return true;
        }

        private static bool TryReadTime(string s, int end, int i, bool behindT, out long ticks)
        {
            ticks = 0;
            int stop = DigitRunEnd(s, i, end);
            if (stop == i || stop - i > 2 || (behindT && stop - i < 2)) return false;
            int hour = DigitValue(s, i, stop);
            i = stop;
            if (i >= end || s[i] != ':') return false;
            i = i + 1;
            stop = DigitRunEnd(s, i, end);
            if (stop - i != 2) return false;
            int minute = DigitValue(s, i, stop);
            i = stop;

            int second = 0;
            long fraction = 0;
            if (i < end && s[i] == ':')
            {
                i = i + 1;
                stop = DigitRunEnd(s, i, end);
                if (stop - i != 2) return false;
                second = DigitValue(s, i, stop);
                i = stop;
                if (i < end && s[i] == '.')
                {
                    i = i + 1;
                    stop = DigitRunEnd(s, i, end);
                    int length = stop - i;
                    if (length < 1 || length > 7) return false;
                    long scale = TicksPerSecond / 10;
                    for (int j = i; j < stop; j++)
                    {
                        fraction = fraction + (long)(s[j] - '0') * scale;
                        scale = scale / 10;
                    }
                    i = stop;
                }
            }

            bool pm = false;
            bool haveDesignator = false;
            while (i < end && Char.IsWhiteSpace(s[i])) i = i + 1;
            if (i < end)
            {
                if (behindT || i + 2 > end) return false;
                char lead = s[i];
                char mark = s[i + 1];
                if (mark != 'M' && mark != 'm') return false;
                if (lead == 'P' || lead == 'p') pm = true;
                else if (lead != 'A' && lead != 'a') return false;
                haveDesignator = true;
                i = i + 2;
                while (i < end && Char.IsWhiteSpace(s[i])) i = i + 1;
            }
            if (i != end) return false;

            if (haveDesignator)
            {
                if (hour < 1 || hour > 12) return false;
                if (pm) { if (hour != 12) hour = hour + 12; }
                else if (hour == 12) hour = 0;
            }
            else if (hour > 23) return false;
            if (minute > 59 || second > 59) return false;

            ticks = TimeToTicks(hour, minute, second) + fraction;
            return true;
        }

        private static int DigitRunEnd(string s, int start, int end)
        {
            int j = start;
            while (j < end && s[j] >= '0' && s[j] <= '9') j = j + 1;
            return j;
        }

        private static int DigitValue(string s, int start, int stop)
        {
            int value = 0;
            for (int j = start; j < stop; j++) value = value * 10 + (s[j] - '0');
            return value;
        }

        private static void AppendPadded(System.Text.StringBuilder builder, int value, int width)
        {
            char[] digits = new char[width];
            int n = value;
            for (int i = width - 1; i >= 0; i--)
            {
                digits[i] = (char)('0' + n % 10);
                n = n / 10;
            }
            for (int i = 0; i < width; i++) builder.Append(digits[i]);
        }

        private static void AppendNumber(System.Text.StringBuilder builder, int value)
        {
            builder.Append(value.ToString());
        }

        public override string ToString()
        {
            return ToString("G", System.Globalization.DateTimeFormatInfo.InvariantInfo);
        }

        public string ToString(string format)
        {
            return ToString(format, System.Globalization.DateTimeFormatInfo.InvariantInfo);
        }

        /// <summary>Formats this value in the general format, under <paramref name="provider"/>.</summary>
        /// <param name="provider">What supplies the format's culture-specific parts, or null.</param>
        /// <returns>The text.</returns>
        public string ToString(IFormatProvider provider)
        {
            return ToString(null, provider);
        }

        public string ToString(string format, IFormatProvider provider)
        {
            System.Globalization.DateTimeFormatInfo dtfi = GetFormatInfo(provider);
            if (format == null || format.Length == 0) format = "G";
            string pattern = (format.Length == 1) ? ExpandStandard(format[0], dtfi, InternalKindBits) : format;
            return Format(this, pattern, dtfi);
        }


        /// <summary>Formats this value as a long date, in the current culture's long date pattern, the
        /// "D" format: under the invariant culture, "dddd, dd MMMM yyyy".</summary>
        /// <returns>The text.</returns>
        public string ToLongDateString()
        {
            return ToString("D", System.Globalization.DateTimeFormatInfo.CurrentInfo);
        }

        /// <summary>Formats this value as a long time, in the current culture's long time pattern, the
        /// "T" format: under the invariant culture, "HH:mm:ss".</summary>
        /// <returns>The text.</returns>
        public string ToLongTimeString()
        {
            return ToString("T", System.Globalization.DateTimeFormatInfo.CurrentInfo);
        }

        /// <summary>Formats this value as a short date, in the current culture's short date pattern,
        /// the "d" format: under the invariant culture, "MM/dd/yyyy".</summary>
        /// <returns>The text.</returns>
        public string ToShortDateString()
        {
            return ToString("d", System.Globalization.DateTimeFormatInfo.CurrentInfo);
        }

        /// <summary>Formats this value as a short time, in the current culture's short time pattern,
        /// the "t" format: under the invariant culture, "HH:mm".</summary>
        /// <returns>The text.</returns>
        public string ToShortTimeString()
        {
            return ToString("t", System.Globalization.DateTimeFormatInfo.CurrentInfo);
        }

        private static System.Globalization.DateTimeFormatInfo GetFormatInfo(IFormatProvider provider)
        {
            if (provider != null)
            {
                System.Globalization.DateTimeFormatInfo formatInfo = provider.GetFormat(typeof(System.Globalization.DateTimeFormatInfo)) as System.Globalization.DateTimeFormatInfo;
                if (formatInfo != null) return formatInfo;
            }
            return System.Globalization.DateTimeFormatInfo.InvariantInfo;
        }

        private static string ExpandStandard(char format, System.Globalization.DateTimeFormatInfo dtfi, long kindBits)
        {
            switch (format)
            {
                case 'd': return dtfi.ShortDatePattern;
                case 'D': return dtfi.LongDatePattern;
                case 't': return dtfi.ShortTimePattern;
                case 'T': return dtfi.LongTimePattern;
                case 'f': return dtfi.LongDatePattern + " " + dtfi.ShortTimePattern;
                case 'F': return dtfi.FullDateTimePattern;
                case 'g': return dtfi.ShortDatePattern + " " + dtfi.ShortTimePattern;
                case 'G': return dtfi.ShortDatePattern + " " + dtfi.LongTimePattern;
                case 's': return "yyyy-MM-ddTHH:mm:ss";
                case 'u': return "yyyy-MM-dd HH:mm:ssZ";
                case 'o':
                case 'O':
                    if (kindBits == KindBitsUtc) return "yyyy-MM-ddTHH:mm:ss.fffffff'Z'";
                    // Local times use the same zero offset as ToUniversalTime.
                    if (kindBits == KindBitsLocal) return "yyyy-MM-ddTHH:mm:ss.fffffff'+00:00'";
                    return "yyyy-MM-ddTHH:mm:ss.fffffff";
                case 'r':
                case 'R': return "ddd, dd MMM yyyy HH:mm:ss 'GMT'";
                case 'm':
                case 'M': return "MMMM dd";
                case 'y':
                case 'Y': return "yyyy MMMM";
                default: throw new FormatException("Invalid format string for DateTime.");
            }
        }

        private static bool IsDateTimeSpecifier(char c)
        {
            return c == 'y' || c == 'M' || c == 'd' || c == 'H' || c == 'h'
                || c == 'm' || c == 's' || c == 't' || c == 'f' || c == 'F';
        }

        private static string Format(DateTime dt, string pattern, System.Globalization.DateTimeFormatInfo dtfi)
        {
            System.Text.StringBuilder result = new System.Text.StringBuilder();
            int i = 0;
            int n = pattern.Length;
            while (i < n)
            {
                char c = pattern[i];
                if (c == '\'' || c == '"')
                {
                    char quote = c;
                    i = i + 1;
                    while (i < n && pattern[i] != quote) { result.Append(pattern[i]); i = i + 1; }
                    if (i < n) i = i + 1;
                }
                else if (c == '\\')
                {
                    if (i + 1 < n) { result.Append(pattern[i + 1]); i = i + 2; }
                    else i = i + 1;
                }
                else if (IsDateTimeSpecifier(c))
                {
                    int count = 1;
                    while (i + count < n && pattern[i + count] == c) count = count + 1;
                    AppendField(result, dt, c, count, dtfi);
                    i = i + count;
                }
                else if (c == '/') { result.Append(dtfi.DateSeparator); i = i + 1; }
                else if (c == ':') { result.Append(dtfi.TimeSeparator); i = i + 1; }
                else { result.Append(c); i = i + 1; }
            }
            return result.ToString();
        }

        private static void AppendField(System.Text.StringBuilder result, DateTime dt, char c, int count, System.Globalization.DateTimeFormatInfo dtfi)
        {
            if (c == 'y')
            {
                int year = dt.Year;
                if (count == 1) AppendNumber(result, year % 100);
                else if (count == 2) AppendPadded(result, year % 100, 2);
                else AppendPadded(result, year, count);
            }
            else if (c == 'M')
            {
                int month = dt.Month;
                if (count == 1) AppendNumber(result, month);
                else if (count == 2) AppendPadded(result, month, 2);
                else if (count == 3) result.Append(dtfi.GetAbbreviatedMonthName(month));
                else result.Append(dtfi.GetMonthName(month));
            }
            else if (c == 'd')
            {
                if (count == 1) AppendNumber(result, dt.Day);
                else if (count == 2) AppendPadded(result, dt.Day, 2);
                else if (count == 3) result.Append(dtfi.GetAbbreviatedDayName(dt.DayOfWeek));
                else result.Append(dtfi.GetDayName(dt.DayOfWeek));
            }
            else if (c == 'H')
            {
                if (count == 1) AppendNumber(result, dt.Hour);
                else AppendPadded(result, dt.Hour, 2);
            }
            else if (c == 'h')
            {
                int h12 = dt.Hour % 12;
                if (h12 == 0) h12 = 12;
                if (count == 1) AppendNumber(result, h12);
                else AppendPadded(result, h12, 2);
            }
            else if (c == 'm')
            {
                if (count == 1) AppendNumber(result, dt.Minute);
                else AppendPadded(result, dt.Minute, 2);
            }
            else if (c == 's')
            {
                if (count == 1) AppendNumber(result, dt.Second);
                else AppendPadded(result, dt.Second, 2);
            }
            else if (c == 't')
            {
                string designator = (dt.Hour < 12) ? dtfi.AMDesignator : dtfi.PMDesignator;
                if (count == 1) { if (designator.Length > 0) result.Append(designator[0]); }
                else result.Append(designator);
            }
            else if (c == 'f' || c == 'F')
            {
                long fraction = dt.Ticks % TicksPerSecond;
                char[] digits = new char[7];
                long f = fraction;
                for (int k = 6; k >= 0; k--) { digits[k] = (char)('0' + (int)(f % 10)); f = f / 10; }
                int take = count;
                if (take > 7) take = 7;
                if (c == 'F') { while (take > 0 && digits[take - 1] == '0') take = take - 1; }
                for (int k = 0; k < take; k++) result.Append(digits[k]);
            }
        }
    }
}
