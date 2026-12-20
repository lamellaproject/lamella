// Lamella managed corlib (from scratch). -- System.MarshalByRefObject
namespace System
{
    /// <summary>The base class for objects that remoting passes by reference, rather than by copy, across an
    /// application domain boundary.</summary>
    /// <remarks>This runtime has no remoting, so deriving from this class changes nothing about how an object
    /// behaves. A class derives from it so that it keeps the base class it has in .NET, and code written for .NET
    /// that relies on that base builds here unchanged.</remarks>
    public abstract class MarshalByRefObject
    {
        /// <summary>Initializes the part of a new object that this base class declares. Only a derived class calls
        /// it.</summary>
        protected MarshalByRefObject() { }
    }
}
