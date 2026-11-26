namespace Lamella.Runtime
{
    // The runner reads this type's single static field after a void entry point returns.
    internal sealed class ProcessStatus
    {
        private ProcessStatus() { }
        private static int code;

        internal static int Code
        {
            get { return code; }
            set { code = value; }
        }
    }
}
