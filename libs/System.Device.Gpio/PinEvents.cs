// Lamella.Hardware -- the pin-change event registry, in the System.Device.Gpio assembly.
using System;
using System.Device.Gpio;

namespace Lamella.Hardware
{
    /// <summary>Routes pin-change interrupts to the handlers registered for them.</summary>
    internal sealed class PinEvents
    {
        private PinEvents() { }

        private sealed class Row
        {
            internal readonly object Sender;
            internal readonly int Token;
            internal readonly int Pin;
            internal readonly PinEventTypes Wanted;
            internal readonly PinChangeEventHandler Handler;

            internal Row(object sender, int token, int pin, PinEventTypes wanted, PinChangeEventHandler handler)
            {
                Sender = sender;
                Token = token;
                Pin = pin;
                Wanted = wanted;
                Handler = handler;
            }
        }

        private static Row[] rows;

#if LAMELLA_SURFACE_THREADS
        private static readonly object gate = new object();
#endif

        private static int lost;

        /// <summary>How many times the queue between the interrupt handler and this class has
        /// dropped events because it was full.</summary>
        /// <remarks>
        /// Losing an edge under a burst is permitted -- the GPIO surface does not promise every edge
        /// is delivered -- but losing one silently is a different claim. A handler that sees three
        /// edges where five happened cannot tell that from three edges having happened, and nothing
        /// else in the program can tell it either. This count is what makes the difference
        /// answerable. It counts the gaps rather than the events that are missing, because a burst that
        /// overflowed is one gap in the sequence and not one gap per surviving event.
        /// </remarks>
        public static int LostEvents
        {
            get { return lost; }
        }

        /// <summary>Registers <paramref name="callback"/> to be invoked when the line the board
        /// identifies by <paramref name="token"/> reports an edge in
        /// <paramref name="eventTypes"/>.</summary>
        /// <param name="sender">Passed to the callback as the event's sender, normally the driver.</param>
        /// <param name="token">The board's own identifier for the armed line, carried whole and
        /// never interpreted here.</param>
        /// <param name="pinNumber">The pin as the caller numbered it, reported back on the event
        /// arguments.</param>
        /// <param name="eventTypes">Which edges this callback wants.</param>
        /// <param name="callback">The handler to invoke.</param>
        /// <remarks>The callbacks run one after the other on one background thread, which the program's first
        /// registration makes.</remarks>
        /// <exception cref="System.OutOfMemoryException">There is no room for that thread.</exception>
        public static void Register(
            object sender, int token, int pinNumber, PinEventTypes eventTypes, PinChangeEventHandler callback)
        {
            if ((object)callback == null)
            {
                throw new ArgumentNullException("callback");
            }
#if LAMELLA_SURFACE_THREADS
            StartThread();
            lock (gate) { Add(sender, token, pinNumber, eventTypes, callback); }
#else
            Add(sender, token, pinNumber, eventTypes, callback);
#endif
        }

        private static void Add(
            object sender, int token, int pinNumber, PinEventTypes eventTypes, PinChangeEventHandler callback)
        {
            int count = rows == null ? 0 : rows.Length;
            int at = 0;
            while (at < count && (rows[at].Token != token || rows[at].Pin != pinNumber || rows[at].Wanted != eventTypes
                || rows[at].Sender != sender))
            {
                at = at + 1;
            }
            Row[] next = new Row[at < count ? count : count + 1];
            for (int i = 0; i < count; i = i + 1) next[i] = rows[i];
            if (at < count) callback = (PinChangeEventHandler)Delegate.Combine(rows[at].Handler, callback);
            next[at] = new Row(sender, token, pinNumber, eventTypes, callback);
            rows = next;
        }

        /// <summary>Removes <paramref name="callback"/> from every registration made for
        /// <paramref name="token"/>. Does nothing if there is none.</summary>
        public static void Unregister(int token, PinChangeEventHandler callback)
        {
#if LAMELLA_SURFACE_THREADS
            lock (gate) { Remove(token, callback); }
#else
            Remove(token, callback);
#endif
        }

        private static void Remove(int token, PinChangeEventHandler callback)
        {
            if (rows == null) return;
            Row[] left = new Row[rows.Length];
            int count = 0;
            for (int i = 0; i < rows.Length; i = i + 1)
            {
                Row row = rows[i];
                if (row.Token == token)
                {
                    PinChangeEventHandler handler = (PinChangeEventHandler)Delegate.Remove(row.Handler, callback);
                    if ((object)handler == null) continue;
                    row = new Row(row.Sender, row.Token, row.Pin, row.Wanted, handler);
                }
                left[count] = row;
                count = count + 1;
            }
            Row[] next = new Row[count];
            for (int i = 0; i < count; i = i + 1) next[i] = left[i];
            rows = next;
        }

#if LAMELLA_SURFACE_THREADS
        [Lamella.Runtime.RuntimeProvided] private static void StartThread() { }
#endif

        internal static void Dispatch(int token, bool level)
        {
            PinEventTypes changeType = level ? PinEventTypes.Rising : PinEventTypes.Falling;
            Row[] current = rows;
            if (current == null) return;
            for (int i = 0; i < current.Length; i = i + 1)
            {
                Row row = current[i];
                if (row.Token != token)
                {
                    continue;
                }
                if ((row.Wanted & changeType) == PinEventTypes.None)
                {
                    continue;
                }
                row.Handler(row.Sender, new PinValueChangedEventArgs(changeType, row.Pin));
            }
        }

        internal static void ReportLost()
        {
            lost = lost + 1;
        }
    }
}
