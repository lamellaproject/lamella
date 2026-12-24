// Lamella System.Device.I2c -- the dotnet/iot I2C API, in the System.Device.Gpio assembly.
using Lamella.Hardware;

namespace System.Device.I2c
{
    /// <summary>The communications channel to a device on an I2C bus.</summary>
    /// <remarks>The transfers on a bus run one after another, whichever threads ask for them. A pin-change callback
    /// interrupts the program's threads and cannot wait for one of them: a transfer that it asks for while a thread uses
    /// the bus throws an <see cref="System.IO.IOException"/>. Let the callback wake a thread that does the
    /// transfer.</remarks>
    public abstract class I2cDevice : System.IDisposable
    {
        /// <summary>Initializes the base class.</summary>
        protected I2cDevice()
        {
        }

        /// <summary>The connection settings of the device. The settings are immutable after
        /// the device is created, so the returned object is a clone.</summary>
        public abstract I2cConnectionSettings ConnectionSettings { get; }

        /// <summary>Reads data from the device, filling <paramref name="buffer"/> in one
        /// transaction.</summary>
        public abstract void Read(System.Span<byte> buffer);

        /// <summary>Reads a byte from the device.</summary>
        public virtual byte ReadByte()
        {
            byte[] buffer = new byte[1];
            Read(new System.Span<byte>(buffer));
            return buffer[0];
        }

        /// <summary>Writes <paramref name="buffer"/> to the device in one transaction.</summary>
        public abstract void Write(System.ReadOnlySpan<byte> buffer);

        /// <summary>Writes a byte to the device.</summary>
        public virtual void WriteByte(byte value)
        {
            byte[] buffer = new byte[1];
            buffer[0] = value;
            Write(new System.ReadOnlySpan<byte>(buffer));
        }

        /// <summary>Performs an atomic write-then-read: the write bytes go out, a RESTART
        /// condition (not a STOP) follows, and the read fills <paramref name="readBuffer"/>
        /// -- the register-read idiom.</summary>
        public abstract void WriteRead(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer);

        /// <summary>Creates a communications channel to the device described by
        /// <paramref name="settings"/>, over the driver of the bus
        /// <see cref="I2cConnectionSettings.BusId"/> names on the board the program was built for.
        /// The driver is shared by every device on the bus, so disposing this device does not
        /// dispose it -- the same sharing a device created through <see cref="I2cBus.CreateDevice"/>
        /// already has.</summary>
        /// <exception cref="System.IO.IOException">The board has no such bus, or the program was
        /// built for no board.</exception>
        public static I2cDevice Create(I2cConnectionSettings settings)
        {
            if ((object)settings == null) throw new System.ArgumentNullException("settings");
            return new DriverI2cDevice(settings.Clone(), I2cBus.Open(settings.BusId), false);
        }

        /// <summary>Disposes this instance.</summary>
        public void Dispose()
        {
            Dispose(true);
        }

        /// <summary>Disposes this instance.</summary>
        protected virtual void Dispose(bool disposing)
        {
        }
    }

    internal sealed class DriverI2cDevice : I2cDevice
    {
        private readonly I2cConnectionSettings _settings;
        private readonly I2cDriver _driver;
        private readonly bool _ownsDriver;
        private readonly byte[] _one;

        internal DriverI2cDevice(I2cConnectionSettings settings, I2cDriver driver, bool ownsDriver)
        {
            _settings = settings;
            _driver = driver;
            _ownsDriver = ownsDriver;
            _one = new byte[1];
        }

        public override I2cConnectionSettings ConnectionSettings
        {
            get { return _settings.Clone(); }
        }

        public override void Read(System.Span<byte> buffer)
        {
            int address = MessageAddress();
            if (buffer.Length == 0) throw new System.ArgumentException("buffer cannot be empty.", "buffer");
            RequireSevenBits(address);
            int status;
            EnterBus();
            try
            {
                status = _driver.Read(address, buffer, buffer.Length);
            }
            finally
            {
                ExitBus();
            }
            Check(status, false);
        }

        public override byte ReadByte()
        {
            int address = MessageAddress();
            RequireSevenBits(address);
            int status;
            byte value;
            EnterBus();
            try
            {
                status = _driver.Read(address, new System.Span<byte>(_one), 1);
                value = _one[0];
            }
            finally
            {
                ExitBus();
            }
            Check(status, false);
            return value;
        }

        public override void Write(System.ReadOnlySpan<byte> buffer)
        {
            int address = MessageAddress();
            RequireSevenBits(address);
            int status;
            EnterBus();
            try
            {
                status = _driver.Write(address, buffer, buffer.Length);
            }
            finally
            {
                ExitBus();
            }
            Check(status, true);
        }

        public override void WriteByte(byte value)
        {
            int address = MessageAddress();
            RequireSevenBits(address);
            int status;
            EnterBus();
            try
            {
                _one[0] = value;
                status = _driver.Write(address, new System.ReadOnlySpan<byte>(_one), 1);
            }
            finally
            {
                ExitBus();
            }
            Check(status, true);
        }

        public override void WriteRead(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer)
        {
            int address = MessageAddress();
            if (readBuffer.Length == 0) throw new System.ArgumentException("readBuffer cannot be empty.", "readBuffer");
            RequireSevenBits(address);
            int status;
            EnterBus();
            try
            {
                status = _driver.WriteRead(address, writeBuffer, writeBuffer.Length, readBuffer, readBuffer.Length);
            }
            finally
            {
                ExitBus();
            }
            Check(status, true);
        }

        private void EnterBus()
        {
#if LAMELLA_SURFACE_THREADS
            if (PinEvents.Calling) Buses.EnterFromCallback(_driver, "I2C bus ", _settings.BusId);
            else System.Threading.Monitor.Enter(_driver);
#endif
        }

        private void ExitBus()
        {
#if LAMELLA_SURFACE_THREADS
            System.Threading.Monitor.Exit(_driver);
#endif
        }

        private int MessageAddress()
        {
            int address = _settings.DeviceAddress;
            if (address < 0 || address > 0xFFFF) throw new System.ArgumentOutOfRangeException("deviceAddress");
            return address;
        }

        private static void RequireSevenBits(int address)
        {
            if (address <= 0x7F) return;
            throw new System.IO.IOException("address 0x" + address.ToString("X2") + " is not a 7-bit I2C address");
        }

        private void Check(int status, bool writing)
        {
            if (status == I2cDriver.Ok) return;
            string address = "0x" + _settings.DeviceAddress.ToString("X2");
            if (status == I2cDriver.AddressNack)
            {
                throw new System.IO.IOException("no acknowledgment from address " + address);
            }
            if (status == I2cDriver.DataNack)
            {
                throw new System.IO.IOException(writing
                    ? "no acknowledgment while writing to " + address
                    : "no acknowledgment while reading from " + address);
            }
            if (status == I2cDriver.TimedOut)
            {
                throw new System.IO.IOException(
                    "I2C transfer timed out for address " + address + " on bus " + _settings.BusId +
                    ": a device held the clock low too long, or a line is stuck.");
            }
            if (status == I2cDriver.InvalidRequest)
            {
                throw new System.IO.IOException(
                    "I2C transfer to address " + address + " on bus " + _settings.BusId +
                    " was refused before it started.");
            }
            throw new System.IO.IOException(
                "I2C transfer failed for address " + address + " on bus " + _settings.BusId +
                " (status " + status + ").");
        }

        protected override void Dispose(bool disposing)
        {
            if (disposing && _ownsDriver)
            {
                _driver.Dispose();
            }
        }
    }
}
