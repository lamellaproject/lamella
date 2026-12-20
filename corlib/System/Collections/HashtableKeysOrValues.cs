// Lamella managed corlib (from scratch). -- System.Collections.HashtableKeysOrValues
namespace System.Collections
{
    internal class HashtableKeysOrValues : ICollection
    {
        private Hashtable table;
        private int kind;

        public HashtableKeysOrValues(Hashtable table, int kind)
        {
            this.table = table;
            this.kind = kind;
        }

        // A view counts the entries itself, and asks the table whether it is synchronized and for
        // its root, so a derived table's overrides of those two answer for its views, as on .NET.
        public int Count { get { return table.EntryCount; } }

        public IEnumerator GetEnumerator() { return new HashtableEnumerator(table, kind); }

        public void CopyTo(System.Array array, int index) { table.CopyTo(array, index, kind); }

        public bool IsSynchronized { get { return table.IsSynchronized; } }
        public object SyncRoot { get { return table.SyncRoot; } }
    }
}
