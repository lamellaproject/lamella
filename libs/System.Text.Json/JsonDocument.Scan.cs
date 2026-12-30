#if LAMELLA_SURFACE_NETCORE_2_1
namespace System.Text.Json
{
    public sealed partial class JsonDocument
    {
        // All offsets below refer to previously validated JSON. A quote
        // after a backslash belongs to the text (RFC 8259 section 7).
        internal static int AfterString(ReadOnlySpan<byte> bytes, int start)
        {
            int i = start + 1;
            while (bytes[i] != '"')
            {
                if (bytes[i] == '\\') i++;
                i++;
            }
            return i + 1;
        }

        private static int AfterComment(ReadOnlySpan<byte> bytes, int start)
        {
            int i = start + 2;
            if (bytes[start + 1] == '/')
            {
                while (i < bytes.Length && bytes[i] != '\r' && bytes[i] != '\n') i++;
                return i;
            }
            while (bytes[i] != '*' || bytes[i + 1] != '/') i++;
            return i + 2;
        }

        // The colon separates a name from its value and a comma separates
        // siblings. Neither can appear here as part of a string or number.
        internal static int Next(ReadOnlySpan<byte> bytes, int i)
        {
            while (true)
            {
                byte b = bytes[i];
                if (b <= 32 || b == ',' || b == ':') i++;
                else if (b == '/') i = AfterComment(bytes, i);
                else return i;
            }
        }

        internal static int AfterValue(ReadOnlySpan<byte> bytes, int start)
        {
            byte first = bytes[start];
            if (first == '"') return AfterString(bytes, start);
            int i = start + 1;
            if (first != '[' && first != '{')
            {
                // A primitive child ends before whitespace, a comment or
                // the next separator or closing delimiter.
                while (i < bytes.Length)
                {
                    byte b = bytes[i];
                    if (b <= 32 || b == ',' || b == ']' || b == '}' || b == '/') break;
                    i++;
                }
                return i;
            }

            int depth = 1;
            while (depth > 0)
            {
                byte b = bytes[i++];
                if (b == '"') i = AfterString(bytes, i - 1);
                else if (b == '/') i = AfterComment(bytes, i - 1);
                else if (b == '[' || b == '{') depth++;
                else if (b == ']' || b == '}') depth--;
            }
            return i;
        }

        // Compare decoded names without allocating a string per property.
        // Keep malformed UTF-8 bytes distinct from valid Unicode scalars.
        private static int NameUnit(ReadOnlySpan<byte> bytes, ref int i)
        {
            byte b = bytes[i];
            if (b == '\\')
            {
                i++;
                return Utf8JsonReader.Escape(bytes, ref i);
            }
            int start = i;
            int scalar = Utf8JsonReader.Utf8(bytes, ref i);
            if (scalar >= 0) return scalar;
            i = start + 1;
            return -1 - b;
        }

        private static bool SameName(ReadOnlySpan<byte> a, ReadOnlySpan<byte> b)
        {
            int i = 0;
            int j = 0;
            while (i < a.Length && j < b.Length)
                if (NameUnit(a, ref i) != NameUnit(b, ref j)) return false;
            return i == a.Length && j == b.Length;
        }

        private static void CheckObject(ReadOnlySpan<byte> bytes, int start)
        {
            int first = Next(bytes, start + 1);
            int current = first;
            while (bytes[current] != '}')
            {
                int end = AfterString(bytes, current);
                ReadOnlySpan<byte> name = bytes.Slice(current + 1, end - current - 2);
                int i = 0;
                while (i < name.Length) NameUnit(name, ref i);

                int prior = first;
                while (prior < current)
                {
                    int stop = AfterString(bytes, prior);
                    if (SameName(name, bytes.Slice(prior + 1, stop - prior - 2)))
                    {
                        string decoded = Utf8JsonReader.Quoted(bytes.Slice(current, end - current)).GetString();
                        throw new JsonException("Duplicate property '" + decoded + "' encountered during deserialization.");
                    }
                    prior = Next(bytes, AfterValue(bytes, Next(bytes, stop)));
                }
                current = Next(bytes, AfterValue(bytes, Next(bytes, end)));
            }
        }

        // RFC 8259 section 4 recommends unique names within each object.
        // Check completed objects from the inside out, after syntax errors
        // have been ruled out. Keep one offset per open object.
        private static void CheckNames(ReadOnlySpan<byte> bytes)
        {
            int[] starts = null;
            int count = 0;
            int i = 0;
            while (i < bytes.Length)
            {
                byte b = bytes[i++];
                if (b == '"') i = AfterString(bytes, i - 1);
                else if (b == '/') i = AfterComment(bytes, i - 1);
                else if (b == '{')
                {
                    if (starts == null) starts = new int[8];
                    if (count == starts.Length)
                    {
                        int[] larger = new int[count * 2];
                        Array.Copy(starts, 0, larger, 0, count);
                        starts = larger;
                    }
                    starts[count++] = i - 1;
                }
                else if (b == '}') CheckObject(bytes, starts[--count]);
            }
        }
    }
}
#endif
