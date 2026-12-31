// Lamella managed corlib (from scratch). -- System.Version
namespace System
{
    public sealed class Version : IComparable
    {
        private int _major;
        private int _minor;
        private int _build;
        private int _revision;

        private static void Reject(int negative)
        {
            if (negative < 0)
            {
                throw new ArgumentOutOfRangeException();
            }
        }

        public Version(int major, int minor)
        {
            Reject(major); Reject(minor);
            _major = major; _minor = minor; _build = -1; _revision = -1;
        }

        public Version(int major, int minor, int build)
        {
            Reject(major); Reject(minor); Reject(build);
            _major = major; _minor = minor; _build = build; _revision = -1;
        }

        public Version(int major, int minor, int build, int revision)
        {
            Reject(major); Reject(minor); Reject(build); Reject(revision);
            _major = major; _minor = minor; _build = build; _revision = revision;
        }

        /// <summary>Creates version 0.0, with no build and no revision number (both -1).</summary>
        public Version()
        {
            _major = 0; _minor = 0; _build = -1; _revision = -1;
        }

        /// <summary>Creates a version from its text, "major.minor[.build[.revision]]": two to four
        /// whole numbers between dots, each read as Int32.Parse reads NumberStyles.Integer (white space
        /// around it and a sign before it are allowed), and none below 0.</summary>
        /// <param name="version">The text to read.</param>
        /// <exception cref="ArgumentNullException"><paramref name="version"/> is null.</exception>
        /// <exception cref="ArgumentException">The text has fewer than two parts or more than
        /// four.</exception>
        /// <exception cref="FormatException">A part is not a whole number.</exception>
        /// <exception cref="OverflowException">A part is too large for an int.</exception>
        /// <exception cref="ArgumentOutOfRangeException">A part is below 0.</exception>
        public Version(string version)
        {
            if ((object)version == null) throw new ArgumentNullException("input");
            int majorEnd = version.IndexOf('.');
            if (majorEnd < 0) throw TooShortOrTooLong();
            int minorEnd = version.IndexOf('.', majorEnd + 1);
            int buildEnd = -1;
            if (minorEnd >= 0)
            {
                buildEnd = version.IndexOf('.', minorEnd + 1);
                if (buildEnd >= 0 && version.IndexOf('.', buildEnd + 1) >= 0) throw TooShortOrTooLong();
            }
            _major = Part(version, 0, majorEnd, "input");
            _build = -1;
            _revision = -1;
            if (minorEnd < 0)
            {
                _minor = Part(version, majorEnd + 1, version.Length, "input");
                return;
            }
            _minor = Part(version, majorEnd + 1, minorEnd, "input");
            if (buildEnd < 0)
            {
                _build = Part(version, minorEnd + 1, version.Length, "build");
                return;
            }
            _build = Part(version, minorEnd + 1, buildEnd, "build");
            _revision = Part(version, buildEnd + 1, version.Length, "revision");
        }

        private static ArgumentException TooShortOrTooLong()
        {
            return new ArgumentException("Version string portion was too short or too long.", "input");
        }

        private static int Part(string version, int start, int end, string name)
        {
            ulong bits;
            int outcome = NumberParser.ScanWholeNumber(version.Substring(start, end - start), (int)System.Globalization.NumberStyles.Integer, 8, 2147483647UL, 2147483648UL, out bits);
            if (outcome != NumberParser.Done) NumberParser.Refuse(outcome, version, "Value was either too large or too small for an Int32.");
            int value = (int)bits;
            System.Text.Encoding.RequireNonNegativeValue(value, name);
            return value;
        }

        public int Major { get { return _major; } }
        public int Minor { get { return _minor; } }
        public int Build { get { return _build; } }
        public int Revision { get { return _revision; } }

        public override string ToString()
        {
            string text = _major.ToString() + "." + _minor.ToString();
            if (_build >= 0)
            {
                text = text + "." + _build.ToString();
                if (_revision >= 0) text = text + "." + _revision.ToString();
            }
            return text;
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public int CompareTo(Version value)
#else
        private int CompareTo(Version value)
#endif
        {
            if ((object)value == null) return 1;
            if (_major != value._major) return _major > value._major ? 1 : -1;
            if (_minor != value._minor) return _minor > value._minor ? 1 : -1;
            if (_build != value._build) return _build > value._build ? 1 : -1;
            if (_revision != value._revision) return _revision > value._revision ? 1 : -1;
            return 0;
        }

        public int CompareTo(object version)
        {
            if (version == null) return 1;
            Version other = version as Version;
            if ((object)other == null) throw new ArgumentException("Argument must be of type Version.");
            return CompareTo(other);
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public bool Equals(Version obj)
#else
        private bool Equals(Version obj)
#endif
        {
            if ((object)obj == null) return false;
            return _major == obj._major && _minor == obj._minor
                && _build == obj._build && _revision == obj._revision;
        }

        public override bool Equals(object obj)
        {
            return Equals(obj as Version);
        }

        public override int GetHashCode()
        {
            return (_major & 0x0F) << 28 | (_minor & 0xFF) << 20 | (_build & 0xFF) << 12 | (_revision & 0x0FFF);
        }


        /// <summary>Whether two versions are equal: both null, or neither null with the same Major,
        /// Minor, Build and Revision.</summary>
        public static bool operator ==(Version v1, Version v2)
        {
            if ((object)v2 == null) return (object)v1 == null;
            return (object)v2 == (object)v1 || v2.Equals(v1);
        }

        /// <summary>Whether two versions differ: one null and the other not, or a different Major,
        /// Minor, Build or Revision.</summary>
        public static bool operator !=(Version v1, Version v2)
        {
            return !(v1 == v2);
        }

        /// <summary>Whether <paramref name="v1"/> comes before <paramref name="v2"/>, ordering by
        /// Major, Minor, Build and Revision in turn. A null comes before any version.</summary>
        public static bool operator <(Version v1, Version v2)
        {
            if ((object)v1 == null) return (object)v2 != null;
            return v1.CompareTo(v2) < 0;
        }

        /// <summary>Whether <paramref name="v1"/> comes before <paramref name="v2"/> or equals it. A
        /// null comes before any version, and equals another null.</summary>
        public static bool operator <=(Version v1, Version v2)
        {
            if ((object)v1 == null) return true;
            return v1.CompareTo(v2) <= 0;
        }

        /// <summary>Whether <paramref name="v1"/> comes after <paramref name="v2"/>. Any version comes
        /// after a null.</summary>
        public static bool operator >(Version v1, Version v2)
        {
            return v2 < v1;
        }

        /// <summary>Whether <paramref name="v1"/> comes after <paramref name="v2"/> or equals it. Any
        /// version comes after a null, and a null equals another null.</summary>
        public static bool operator >=(Version v1, Version v2)
        {
            return v2 <= v1;
        }
    }
}
