// Lamella managed corlib (from scratch). -- System.Globalization.DateTimeFormatInfo
namespace System.Globalization
{
    public sealed class DateTimeFormatInfo : IFormatProvider
    {
        private string[] _monthNames;
        private string[] _abbreviatedMonthNames;
        private string[] _dayNames;
        private string[] _abbreviatedDayNames;
        private string _amDesignator;
        private string _pmDesignator;
        private string _dateSeparator;
        private string _timeSeparator;
        private string _shortDatePattern;
        private string _longDatePattern;
        private string _shortTimePattern;
        private string _longTimePattern;
        private string _fullDateTimePattern;

        // Keep the names separate from the static initialization of InvariantInfo.
        // A parser can then look up a month or weekday without constructing a formatter.
        internal sealed class InvariantNames
        {
            private InvariantNames() { }

            internal static string Month(int index)
            {
                switch (index)
                {
                    case 0: return "January";
                    case 1: return "February";
                    case 2: return "March";
                    case 3: return "April";
                    case 4: return "May";
                    case 5: return "June";
                    case 6: return "July";
                    case 7: return "August";
                    case 8: return "September";
                    case 9: return "October";
                    case 10: return "November";
                    case 11: return "December";
                    default: return "";
                }
            }

            internal static string Day(int index)
            {
                switch (index)
                {
                    case 0: return "Sunday";
                    case 1: return "Monday";
                    case 2: return "Tuesday";
                    case 3: return "Wednesday";
                    case 4: return "Thursday";
                    case 5: return "Friday";
                    case 6: return "Saturday";
                    default: return "";
                }
            }
        }

        // A new instance holds the invariant culture's names, designators, separators and patterns,
        // as .NET's does; InvariantInfo is one such instance.
        public DateTimeFormatInfo()
        {
            _monthNames = new string[13];
            for (int i = 0; i < 13; i++) _monthNames[i] = InvariantNames.Month(i);
            _abbreviatedMonthNames = new string[] {
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug",
                "Sep", "Oct", "Nov", "Dec", "" };
            _dayNames = new string[7];
            for (int i = 0; i < 7; i++) _dayNames[i] = InvariantNames.Day(i);
            _abbreviatedDayNames = new string[] {
                "Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat" };
            _amDesignator = "AM";
            _pmDesignator = "PM";
            _dateSeparator = "/";
            _timeSeparator = ":";
            _shortDatePattern = "MM/dd/yyyy";
            _longDatePattern = "dddd, dd MMMM yyyy";
            _shortTimePattern = "HH:mm";
            _longTimePattern = "HH:mm:ss";
            _fullDateTimePattern = "dddd, dd MMMM yyyy HH:mm:ss";
        }

        private static readonly DateTimeFormatInfo invariant = new DateTimeFormatInfo();

        public static DateTimeFormatInfo InvariantInfo { get { return invariant; } }
        public static DateTimeFormatInfo CurrentInfo { get { return invariant; } }

        public string[] MonthNames { get { return _monthNames; } }
        public string[] AbbreviatedMonthNames { get { return _abbreviatedMonthNames; } }
        public string[] DayNames { get { return _dayNames; } }
        public string[] AbbreviatedDayNames { get { return _abbreviatedDayNames; } }

        public string AMDesignator { get { return _amDesignator; } }
        public string PMDesignator { get { return _pmDesignator; } }
        public string DateSeparator { get { return _dateSeparator; } }
        public string TimeSeparator { get { return _timeSeparator; } }

        public string ShortDatePattern { get { return _shortDatePattern; } }
        public string LongDatePattern { get { return _longDatePattern; } }
        public string ShortTimePattern { get { return _shortTimePattern; } }
        public string LongTimePattern { get { return _longTimePattern; } }
        public string FullDateTimePattern { get { return _fullDateTimePattern; } }

        public string GetMonthName(int month)
        {
            if (month < 1 || month > 13) throw new ArgumentOutOfRangeException("month");
            return _monthNames[month - 1];
        }

        public string GetAbbreviatedMonthName(int month)
        {
            if (month < 1 || month > 13) throw new ArgumentOutOfRangeException("month");
            return _abbreviatedMonthNames[month - 1];
        }

        public string GetDayName(DayOfWeek dayofweek)
        {
            int day = (int)dayofweek;
            if (day < 0 || day > 6) throw new ArgumentOutOfRangeException("dayofweek");
            return _dayNames[day];
        }

        public string GetAbbreviatedDayName(DayOfWeek dayofweek)
        {
            int day = (int)dayofweek;
            if (day < 0 || day > 6) throw new ArgumentOutOfRangeException("dayofweek");
            return _abbreviatedDayNames[day];
        }

        public object GetFormat(Type formatType)
        {
            if (formatType == typeof(DateTimeFormatInfo)) return this;
            return null;
        }
    }
}
