#if LAMELLA_SURFACE_NETCORE_2_1
using System.Collections;
using System.Collections.Generic;

namespace System.Text.Json
{
    // Positions are relative to the retained root. Every child starts
    // after an opening bracket or brace, so zero can mark the end.
    internal struct JsonChildCursor
    {
        private readonly JsonDocument _owner;
        private readonly int _first;
        private readonly int _firstStart;
        private readonly int _firstEnd;
        private int _offset;
        private int _start;
        private int _end;

        internal JsonChildCursor(JsonElement parent, bool property)
        {
            _owner = parent.Owner;
            ReadOnlySpan<byte> bytes = parent.Data;
            int offset = JsonDocument.Next(bytes, parent.Start + 1);
            if (offset == parent.End - 1)
            {
                _first = 0;
                _firstStart = 0;
                _firstEnd = 0;
            }
            else
            {
                _first = offset;
                _firstStart = property ? JsonDocument.Next(bytes, JsonDocument.AfterString(bytes, offset)) : offset;
                _firstEnd = JsonDocument.AfterValue(bytes, _firstStart);
            }
            _offset = -1;
            _start = 0;
            _end = 0;
        }

        internal bool MoveNext()
        {
            if (_offset == 0) return false;
            if (_offset < 0)
            {
                _offset = _first;
                _start = _firstStart;
                _end = _firstEnd;
                return _offset > 0;
            }

            ReadOnlySpan<byte> bytes = _owner.Bytes;
            int next = JsonDocument.Next(bytes, _end);
            if (bytes[next] == ']' || bytes[next] == '}')
            {
                _offset = 0;
                return false;
            }
            _offset = next;
            _start = _first == _firstStart ? next : JsonDocument.Next(bytes, JsonDocument.AfterString(bytes, next));
            _end = JsonDocument.AfterValue(bytes, _start);
            return true;
        }

        internal JsonElement Element
        {
            get
            {
                if (_offset <= 0) return default;
                return new JsonElement(_owner, _start, _end);
            }
        }

        internal JsonProperty Property
        {
            get
            {
                if (_offset <= 0) return default;
                return new JsonProperty(_offset, Element);
            }
        }

        internal void Reset() { _offset = -1; }
        internal void Dispose() { _offset = 0; }
    }

    public readonly partial struct JsonElement
    {
        /// <summary>Counts the direct elements of this array.</summary>
        /// <exception cref="InvalidOperationException">This element is not an array.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public int GetArrayLength()
        {
            Require(JsonValueKind.Array);
            return Count(false);
        }

#if LAMELLA_SURFACE_NET_9_0
        /// <summary>Counts every property in this object, including repeated names.</summary>
        /// <exception cref="InvalidOperationException">This element is not an object.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public int GetPropertyCount()
        {
            Require(JsonValueKind.Object);
            return Count(true);
        }
#endif

        private int Count(bool property)
        {
            var cursor = new JsonChildCursor(this, property);
            int count = 0;
            while (cursor.MoveNext()) count++;
            return count;
        }

        /// <summary>Visits this array's elements in document order.</summary>
        /// <exception cref="InvalidOperationException">This element is not an array.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public ArrayEnumerator EnumerateArray()
        {
            Require(JsonValueKind.Array);
            return new ArrayEnumerator(this);
        }

        /// <summary>Enumerates the direct elements of an array.</summary>
        public struct ArrayEnumerator : IEnumerable<JsonElement>, IEnumerable, IEnumerator<JsonElement>, IEnumerator, IDisposable
        {
            private JsonChildCursor _cursor;

            internal ArrayEnumerator(JsonElement parent)
            {
                _cursor = new JsonChildCursor(parent, false);
            }

            /// <summary>Gets the current item or its default value outside the sequence.</summary>
            public JsonElement Current { get { return _cursor.Element; } }

            /// <summary>Advances to the next item and returns false at the end.</summary>
            /// <exception cref="ObjectDisposedException">Advancing requires data from a disposed document.</exception>
            public bool MoveNext() { return _cursor.MoveNext(); }

            /// <summary>Positions this enumerator before the first item.</summary>
            public void Reset() { _cursor.Reset(); }

            /// <summary>Positions this enumerator after the last item.</summary>
            public void Dispose() { _cursor.Dispose(); }

            /// <summary>Returns a copy positioned before the first item.</summary>
            public ArrayEnumerator GetEnumerator()
            {
                ArrayEnumerator copy = this;
                copy.Reset();
                return copy;
            }

            /// <summary>Returns an independent enumerator for the same array.</summary>
            IEnumerator<JsonElement> IEnumerable<JsonElement>.GetEnumerator() { return GetEnumerator(); }

            /// <summary>Returns an independent enumerator for the same array.</summary>
            IEnumerator IEnumerable.GetEnumerator() { return GetEnumerator(); }

            /// <summary>Gets the current item as an object.</summary>
            object IEnumerator.Current { get { return Current; } }
        }

        /// <summary>Visits this object's properties in document order.</summary>
        /// <exception cref="InvalidOperationException">This element is not an object.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public ObjectEnumerator EnumerateObject()
        {
            Require(JsonValueKind.Object);
            return new ObjectEnumerator(this);
        }

        /// <summary>Enumerates the direct properties of an object.</summary>
        public struct ObjectEnumerator : IEnumerable<JsonProperty>, IEnumerable, IEnumerator<JsonProperty>, IEnumerator, IDisposable
        {
            private JsonChildCursor _cursor;

            internal ObjectEnumerator(JsonElement parent)
            {
                _cursor = new JsonChildCursor(parent, true);
            }

            /// <summary>Gets the current item or its default value outside the sequence.</summary>
            public JsonProperty Current { get { return _cursor.Property; } }

            /// <summary>Advances to the next item and returns false at the end.</summary>
            /// <exception cref="ObjectDisposedException">Advancing requires data from a disposed document.</exception>
            public bool MoveNext() { return _cursor.MoveNext(); }

            /// <summary>Positions this enumerator before the first item.</summary>
            public void Reset() { _cursor.Reset(); }

            /// <summary>Positions this enumerator after the last item.</summary>
            public void Dispose() { _cursor.Dispose(); }

            /// <summary>Returns a copy positioned before the first item.</summary>
            public ObjectEnumerator GetEnumerator()
            {
                ObjectEnumerator copy = this;
                copy.Reset();
                return copy;
            }

            /// <summary>Returns an independent enumerator for the same object.</summary>
            IEnumerator<JsonProperty> IEnumerable<JsonProperty>.GetEnumerator() { return GetEnumerator(); }

            /// <summary>Returns an independent enumerator for the same object.</summary>
            IEnumerator IEnumerable.GetEnumerator() { return GetEnumerator(); }

            /// <summary>Gets the current item as an object.</summary>
            object IEnumerator.Current { get { return Current; } }
        }
    }
}
#endif
