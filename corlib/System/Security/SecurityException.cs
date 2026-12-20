// Lamella managed corlib (from scratch). -- System.Security.SecurityException
namespace System.Security
{

    /// <summary>The exception thrown when a security check fails, such as when a program may not do
    /// what it asked.</summary>
    public class SecurityException : SystemException
    {
        /// <summary>Creates the exception with the message "Security error.".</summary>
        public SecurityException() : base("Security error.")
        {
        }

        /// <summary>Creates the exception with a message.</summary>
        /// <param name="message">The message that describes the error.</param>
        public SecurityException(string message) : base(message)
        {
        }

        /// <summary>Creates the exception with a message and the exception that caused it.</summary>
        /// <param name="message">The message that describes the error.</param>
        /// <param name="inner">The exception that caused this one, or null.</param>
        public SecurityException(string message, Exception inner) : base(message, inner)
        {
        }
    }
}
