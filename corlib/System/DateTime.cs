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

        // This overload checks milliseconds. TimeToTicks checks the other three fields.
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

        // The Gregorian calendar starts at year one. Years divisible by four are
        // leap years except for centuries that are not divisible by 400.
        public static bool IsLeapYear(int year)
        {
            if (year < 1 || year > 9999)
            {
                throw new ArgumentOutOfRangeException("year");
            }
            return (year % 4 == 0) && ((year % 100 != 0) || (year % 400 == 0));
        }

        // Check the day against the chosen month before adding it to the day count.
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

        // A constructor needs a time of day. Each field must fit its own range.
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
        // truncate toward zero (ECMA-334 7th ed. section 10.3.2).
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

        // Preserve the time of day and clamp the day to the last day of the new month.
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

        // Check the limit before multiplying by twelve. The largest allowed
        // shift of 10,000 years equals the AddMonths limit of 120,000 months.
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

#if LAMELLA_SURFACE_NETFX_2_0
        public int CompareTo(DateTime value)
#else
        private int CompareTo(DateTime value)
#endif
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

#if LAMELLA_SURFACE_NETFX_2_0
        public bool Equals(DateTime value) { return InternalTicks == value.InternalTicks; }
#else
        private bool Equals(DateTime value) { return InternalTicks == value.InternalTicks; }
#endif

        // Only another DateTime with the same ticks compares equal. Kind does not affect equality.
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

        // Local and UTC have the same ticks on this runtime. Conversion changes only Kind.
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

        // Dates follow the invariant Gregorian calendar. A space can separate
        // the date and time. The ISO 8601 'T' separator requires the year first
        // and a 24-hour time with two digits per field.
        // A time alone uses today's date. An explicit zone gives a local
        // DateTime. The local clock here has UTC offset zero.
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
            int i = SkipWhiteSpace(s, 0, end);
            if (i == end) return false;

            int weekday = -1;
            int monthHour = -1;
            bool behindT = false;
            long ticks;
            bool timeOnly = StartsWithTime(s, i, end);
            if (timeOnly) ticks = Today.Ticks;
            else
            {
                bool yearFirst;
                ticks = ReadDate(s, ref i, end, out weekday, out yearFirst, out monthHour);
                if (ticks < 0) return false;
                if (monthHour >= 0) timeOnly = true;
                else if (i < end)
                {
                    // Try the whole weekday before treating its first letter
                    // as the T in an ISO date. Only whitespace may precede T.
                    i = SkipWhiteSpace(s, i, end);
                    int next = SkipCommaOrDot(s, i, end);
                    int day = weekday < 0 ? ReadDateName(s, ref next, end, true) : -1;
                    if (day >= 0)
                    {
                        weekday = day;
                        i = SkipCommaOrDot(s, next, end);
                    }
                    else if (i < end && yearFirst && (s[i] == 'T' || s[i] == 't'))
                    {
                        behindT = true;
                        i = SkipWhiteSpace(s, i + 1, end);
                        if (i == end) return false;
                    }
                    else i = next;
                }
            }

            // A date may be followed directly by a zone, with midnight implied.
            if (i < end && (behindT || (s[i] >= '0' && s[i] <= '9') || IsDesignator(s, i, end)))
            {
                long time;
                if (!TryReadTime(s, ref i, end, behindT, monthHour, out time)) return false;
                ticks += time;
                if (ticks > MaxTicks) return false;
                if (!timeOnly && !behindT && weekday < 0 && i < end)
                {
                    weekday = ReadDateName(s, ref i, end, true);
                    i = SkipWhiteSpace(s, i, end);
                }
            }
            // Check the weekday after a possible carry at midnight, but before
            // changing from the written time zone to the local one.
            if (weekday >= 0 && weekday != (int)new DateTime(ticks).DayOfWeek) return false;

            long kind = KindBitsUnspecified;
            if (i < end)
            {
                int offset;
                if (!TryReadZone(s, i, end, behindT, out offset)) return false;
                // RFC 3339 section 4.2 defines an offset as local time minus UTC.
                ticks -= offset * TicksPerMinute;
                // On the first calendar day .NET wraps a negative time of day
                // into that day. The largest allowed offset is fourteen hours.
                if (ticks < MinTicks) ticks += TicksPerDay;
                if (ticks > MaxTicks) return false;
                kind = KindBitsLocal;
            }
            result = FromDateData(ticks | kind);
            return true;
        }

        // A negative tick count denotes a missing or invalid date.
        private static long ReadDate(string s, ref int i, int end, out int weekday, out bool yearFirst,
            out int monthHour)
        {
            yearFirst = false;
            monthHour = -1;
            weekday = ReadDateName(s, ref i, end, true);
            if (weekday >= 0) i = SkipCommaOrDot(s, i, end);

            int firstLength;
            int first = ReadDateField(s, ref i, end, out firstLength);
            if (first < 0 || !SkipDateSeparator(s, ref i, end)) return -1;
            int secondLength;
            int second = ReadDateField(s, ref i, end, out secondLength);
            if (second < 0) return -1;

            // A word identifies the month. Among numeric fields, three or more
            // digits identify the year. Otherwise the invariant order is M/d/y.
            bool named = firstLength == 0 || secondLength == 0;
            yearFirst = !named && firstLength >= 3;
            bool monthFirst = firstLength == 0 || (!named && !yearFirst);
            int month = monthFirst ? first : second;
            int number = monthFirst ? second : first;
            int digits = monthFirst ? secondLength : firstLength;
            if (month < 1 || month > 12 || digits == 0) return -1;
            if (yearFirst && secondLength > 2) return -1;

            int year;
            int day;
            if (i == end)
            {
                // A month and day use this year. A month and year use day one.
                // A short number before a month name also denotes the year.
                if (digits >= 3 || !monthFirst)
                {
                    year = ExpandYear(number, digits);
                    day = 1;
                }
                else
                {
                    year = Today.Year;
                    day = number;
                }
            }
            else
            {
                int separator = SkipWhiteSpace(s, i, end);
                bool dateSeparator = s[separator] == '-' || s[separator] == '/';
                if (!SkipDateSeparator(s, ref i, end)) return -1;
                int lastStart = i;
                int lastLength;
                int last = ReadDateField(s, ref i, end, out lastLength);
                if (last < 0 || lastLength == 0) return -1;
                // With a month name and two short numbers before a colon,
                // .NET takes those numbers as the hour and minute of today.
                // A slash or hyphen before the second number binds it to the date.
                if (named && !dateSeparator && digits <= 2 && lastLength <= 2 && AtClockColon(s, ref i, end))
                {
                    if (number > 24 || last > 59) return -1;
                    monthHour = number;
                    i = lastStart;
                    return Today.Ticks;
                }
                bool shortWithMark = digits <= 2 && lastLength <= 2
                    && IsDesignator(s, SkipWhiteSpace(s, i, end), end);
                // A short year joined to a month name by '-' or '/' cannot
                // be followed immediately by AM or PM in the invariant culture.
                if (shortWithMark && named && dateSeparator) return -1;
                if (shortWithMark && !named && !dateSeparator)
                {
                    // In "2/5 9 PM" the 9 starts the time. In "2/5/9 PM"
                    // the second slash makes it a year and PM denotes noon.
                    year = Today.Year;
                    day = number;
                    i = lastStart;
                }
                else if (digits >= 3)
                {
                    if (lastLength > 2) return -1;
                    year = number;
                    day = last;
                }
                else
                {
                    day = number;
                    year = ExpandYear(last, lastLength);
                    // With a month name and two short numbers, .NET tries
                    // year then day if day then year is not a calendar date.
                    if (named && lastLength <= 2 && (day == 0 || day > DaysInMonth(year, month)))
                    {
                        year = ExpandYear(number, digits);
                        day = last;
                    }
                }
            }
            if (year < 1 || year > 9999 || day < 1 || day > DaysInMonth(year, month)) return -1;
            return DateToTicks(year, month, day);
        }

        // Invariant GregorianCalendar.TwoDigitYearMax is 2049.
        private static int ExpandYear(int year, int digits)
        {
            if (digits > 2) return year;
            return year + (year <= 49 ? 2000 : 1900);
        }

        private static int SkipWhiteSpace(string s, int i, int end)
        {
            while (i < end && Char.IsWhiteSpace(s[i])) i++;
            return i;
        }

        private static bool SkipDateSeparator(string s, ref int i, int end)
        {
            i = SkipWhiteSpace(s, i, end);
            if (i == end) return false;
            char c = s[i];
            if (c == '-' || c == '/' || c == ',' || c == '.')
                i = SkipWhiteSpace(s, i + 1, end);
            // Each field consumes a whole word or number, so no separator is
            // needed at a change from digits to letters or back (30Jun2026).
            return i < end;
        }

        // A month name has zero digits. A negative result means no field matched.
        private static int ReadDateField(string s, ref int i, int end, out int digits)
        {
            int start = i;
            i = DigitRunEnd(s, start, end);
            digits = i - start;
            if (digits == 0) return ReadDateName(s, ref i, end, false);
            if (digits > 8) return -1;
            return DigitValue(s, start, i);
        }

        private static int ReadDateName(string s, ref int i, int end, bool weekday)
        {
            // Invariant names contain only ASCII letters. Compare a whole
            // word in place, folding the case bit on both sides.
            int stop = i;
            while (stop < end && (s[stop] | 32) >= 'a' && (s[stop] | 32) <= 'z') stop++;
            int length = stop - i;
            if (length < 3) return -1;
            // Invariant abbreviations are the first three letters.
            int count = weekday ? 7 : 12;
            for (int n = 0; n < count; n++)
            {
                string name = weekday ? System.Globalization.DateTimeFormatInfo.InvariantNames.Day(n)
                    : System.Globalization.DateTimeFormatInfo.InvariantNames.Month(n);
                if (length != 3 && name.Length != length) continue;
                int j = 0;
                while (j < length && (s[i + j] | 32) == (name[j] | 32)) j++;
                if (j == length)
                {
                    i = stop;
                    return weekday ? n : n + 1;
                }
            }
            return -1;
        }

        private static bool IsDesignator(string s, int i, int end)
        {
            return i + 1 < end && (s[i + 1] == 'M' || s[i + 1] == 'm')
                && (s[i] == 'A' || s[i] == 'a' || s[i] == 'P' || s[i] == 'p');
        }

        private static int SkipCommaOrDot(string s, int i, int end)
        {
            i = SkipWhiteSpace(s, i, end);
            if (i < end && (s[i] == '.' || s[i] == ',')) i = SkipWhiteSpace(s, i + 1, end);
            return i;
        }

        // A colon after the hour marks a time. Otherwise up to three short
        // numbers separated by spaces, dots or commas need a trailing AM or PM
        // to distinguish a time from a date.
        private static bool StartsWithTime(string s, int i, int end)
        {
            for (int field = 0; field < 3; field++)
            {
                int stop = DigitRunEnd(s, i, end);
                if (stop == i || stop - i > 2 || stop == end) return false;
                if (field == 0 && AtClockColon(s, ref stop, end)) return true;
                i = SkipCommaOrDot(s, stop, end);
                if (IsDesignator(s, i, end)) return true;
            }
            return false;
        }

        // The invariant clock permits whitespace on either side of a colon.
        // The offset at the end of a time has its own separator rules.
        private static bool AtClockColon(string s, ref int i, int end)
        {
            i = SkipWhiteSpace(s, i, end);
            return i < end && s[i] == ':';
        }

        // A colon requires another field. In a time such as "2 5 PM",
        // only a following number continues the clock.
        private static bool NextClockField(string s, ref int i, int end, bool useColons)
        {
            if (useColons)
            {
                if (i == end || s[i] != ':') return false;
                i = SkipWhiteSpace(s, i + 1, end);
                return true;
            }
            int next = SkipCommaOrDot(s, i, end);
            if (next == end || s[next] < '0' || s[next] > '9') return false;
            i = next;
            return true;
        }

        // Behind 'T' each clock field has two digits and no AM or PM follows.
        private static int ReadClockField(string s, ref int i, int end, bool behindT)
        {
            int start = i;
            i = DigitRunEnd(s, start, end);
            int length = i - start;
            if (length > 2 || length < (behindT ? 2 : 1)) return -1;
            return DigitValue(s, start, i);
        }

        private static bool TryReadTime(string s, ref int i, int end, bool behindT, int monthHour, out long ticks)
        {
            ticks = 0;
            int hour = 0;
            int minute = 0;
            int second = 0;
            long fraction = 0;
            // AM or PM by itself after a date starts from hour zero.
            if (behindT || !IsDesignator(s, i, end))
            {
                hour = ReadClockField(s, ref i, end, behindT);
                if (hour < 0 || (monthHour < 0 && hour > 24)) return false;
            }
            bool useColons = AtClockColon(s, ref i, end);
            if (behindT && !useColons) return false;
            if (NextClockField(s, ref i, end, useColons))
            {
                minute = ReadClockField(s, ref i, end, behindT);
                if (minute < 0) return false;
                i = SkipWhiteSpace(s, i, end);
                if (monthHour >= 0)
                {
                    // In "March 4 7:08" the 08 is required but contributes
                    // no time. The two preceding numbers already give 04:07.
                    minute = hour;
                    hour = monthHour;
                }
                else if (minute > 59) return false;
                else if (NextClockField(s, ref i, end, useColons))
                {
                    second = ReadClockField(s, ref i, end, behindT);
                    if (second < 0 || second > 59) return false;
                    if (useColons && i < end && (s[i] == '.' || s[i] == ','))
                    {
                        int start = i + 1;
                        i = DigitRunEnd(s, start, end);
                        if (behindT && i == start) return false;
                        fraction = ReadFraction(s, start, i, hour == 24);
                        if (fraction < 0) return false;
                    }
                }
            }

            i = SkipWhiteSpace(s, i, end);
            if (!behindT && IsDesignator(s, i, end))
            {
                bool pm = s[i] == 'P' || s[i] == 'p';
                if (hour > 23 || (!pm && hour > 12)) return false;
                if (pm && hour < 12) hour += 12;
                if (!pm && hour == 12) hour = 0;
                if (i + 2 < end && (s[i + 2] | 32) >= 'a' && (s[i + 2] | 32) <= 'z') return false;
                i = SkipWhiteSpace(s, i + 2, end);
            }
            else if (!useColons) return false;

            // ISO 8601-1:2019/Amd 1:2022 allows 24:00 only at the end of the day.
            if (hour == 24)
            {
                if (minute != 0 || second != 0) return false;
                ticks = TicksPerDay;
            }
            else ticks = TimeToTicks(hour, minute, second) + fraction;
            return true;
        }

        private static long ReadFraction(string s, int i, int end, bool midnight)
        {
            // At 24:00 .NET tests the fraction before rounding to ticks.
            // The binary64 weight starts at 0.1 and reaches zero at place
            // 324. Check the same places even without floating point.
            if (midnight)
            {
                if (end - i > 323) end = i + 323;
                for (; i < end; i++)
                    if (s[i] != '0') return -1;
                return 0;
            }
#if LAMELLA_SURFACE_FLOAT
            // .NET accumulates decimal places from left to right before rounding
            // to ticks. At a decimal midpoint the binary approximation matters.
            double fraction = 0.0;
            double scale = 0.1;
            for (; i < end; i++)
            {
                fraction += (s[i] - '0') * scale;
                scale *= 0.1;
            }
            return (long)Math.Round(fraction * TicksPerSecond);
#else
            // Without binary floating point, refuse ambiguous half ticks.
            int length = end - i;
            if (length > 8 || (length == 8 && s[end - 1] == '5')) return -1;
            int value = DigitValue(s, i, end);
            if (length == 8) return (value + 5) / 10;
            for (; length < 7; length++) value *= 10;
            return value;
#endif
        }

        private static bool TryReadZone(string s, int i, int end, bool behindT, out int offset)
        {
            offset = 0;
            char sign = s[i];
            if (sign == 'Z' || sign == 'z') return i + 1 == end;
            if (sign != '+' && sign != '-')
                return !behindT && i + 3 == end && (sign == 'G' || sign == 'g')
                    && (s[i + 1] == 'M' || s[i + 1] == 'm') && (s[i + 2] == 'T' || s[i + 2] == 't');

            // With no colon, three or four digits end in two minute digits.
            i++;
            int stop = DigitRunEnd(s, i, end);
            if (stop == i || stop - i > 4) return false;
            int minutes = 0;
            if (stop - i > 2)
            {
                if (stop != end) return false;
                stop -= 2;
                minutes = DigitValue(s, stop, end);
            }
            else if (stop < end)
            {
                if (s[stop] != ':' || end - stop < 2 || end - stop > 3) return false;
                if (DigitRunEnd(s, stop + 1, end) != end) return false;
                minutes = DigitValue(s, stop + 1, end);
            }
            int total = DigitValue(s, i, stop) * 60 + minutes;
            if (minutes > 59 || total > 14 * 60) return false;
            offset = sign == '-' ? -total : total;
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
