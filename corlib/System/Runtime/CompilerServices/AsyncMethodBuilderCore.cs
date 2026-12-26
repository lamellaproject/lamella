// Lamella managed corlib (from scratch). -- System.Runtime.CompilerServices.AsyncMethodBuilderCore
#if LAMELLA_SURFACE_NETFX_4_5
namespace System.Runtime.CompilerServices
{
    internal static class AsyncMethodBuilderCore
    {
        internal static void Start<TStateMachine>(ref TStateMachine stateMachine) where TStateMachine : IAsyncStateMachine
        {
            if (stateMachine == null) { throw new ArgumentNullException("stateMachine"); }
            stateMachine.MoveNext();
        }

        internal static Action Continuation<TStateMachine>(ref TStateMachine stateMachine) where TStateMachine : IAsyncStateMachine
        {
            IAsyncStateMachine kept = stateMachine;
            return new Action(kept.MoveNext);
        }

        internal static void SetStateMachine(IAsyncStateMachine stateMachine)
        {
            if (stateMachine == null) { throw new ArgumentNullException("stateMachine"); }
        }
    }
}
#endif
