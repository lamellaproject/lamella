// Lamella managed corlib (from scratch). -- System.IO.TextWriter
namespace System.IO
{
    public abstract class TextWriter : MarshalByRefObject, IDisposable
    {
        private string _coreNewLine;

        /// <summary>The terminator appended by WriteLine. Assigning null restores the default.</summary>
        public virtual string NewLine
        {
            get { return (object)_coreNewLine == null ? Environment.ConsoleNewLine : _coreNewLine; }
            set { _coreNewLine = value; }
        }

        public virtual void Write(char value) { }

        public virtual void Write(string value)
        {
            if (value == null) return;
            for (int i = 0; i < value.Length; i++)
            {
                Write(value[i]);
            }
        }

        public virtual void Write(int value)
        {
            Write(value.ToString());
        }

        public virtual void WriteLine()
        {
            Write(NewLine);
        }

        public virtual void WriteLine(int value)
        {
            Write(value);
            Write(NewLine);
        }

        public virtual void WriteLine(string value)
        {
            Write(value);
            Write(NewLine);
        }

        public virtual void WriteLine(char value)
        {
            Write(value);
            Write(NewLine);
        }

        public virtual void Flush()
        {
        }

        public virtual void Close()
        {
            Dispose(true);
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public void Dispose()
#else
        void IDisposable.Dispose()
#endif
        {
            Dispose(true);
        }

        protected virtual void Dispose(bool disposing)
        {
        }
    }
}
