// Lamella System.Device.I2c -- the dotnet/iot I2C API, in the System.Device.Gpio assembly.
using Lamella.Hardware;

namespace System.Device.I2c
{
    /// <summary>The communications channel to a device on an I2C bus.</summary>
    /// <remarks>The transfers on a bus run one after another, whichever threads ask for them. A pin-change callback
    /// runs on a thread of its own, so it waits for the bus too.</remarks>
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
            return new DriverI2cDevice(settings.Clone(), I2cBus.Open(settings.BusId), false, null);
        }

        /// <summary>Disposes this instance. It transfers no more, and its <see cref="I2cBus"/> can make another device at
        /// its address.</summary>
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
        private readonly DriverI2cBus _bus;
        private readonly byte[] _one;
        private bool _disposed;

        internal DriverI2cDevice(I2cConnectionSettings settings, I2cDriver driver, bool ownsDriver, DriverI2cBus bus)
        {
            _settings = settings;
            _driver = driver;
            _ownsDriver = ownsDriver;
            _bus = bus;
            _one = new byte[1];
        }

        public override I2cConnectionSettings ConnectionSettings
        {
            get
            {
                RequireInUse();
                return _settings.Clone();
            }
        }

        public override void Read(System.Span<byte> buffer)
        {
            int address = MessageAddress();
            if (buffer.Length == 0) throw new System.ArgumentException("buffer cannot be empty.", "buffer");
            RequireOpenBusAndSevenBits(address);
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
            RequireOpenBusAndSevenBits(address);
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
            RequireOpenBusAndSevenBits(address);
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
            RequireOpenBusAndSevenBits(address);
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
            RequireOpenBusAndSevenBits(address);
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
            System.Threading.Monitor.Enter(_driver);
#endif
        }

        private void ExitBus()
        {
#if LAMELLA_SURFACE_THREADS
            System.Threading.Monitor.Exit(_driver);
#endif
        }

        private void RequireInUse()
        {
            if (_disposed) throw new System.NullReferenceException("This I2C device is disposed.");
        }

        private int MessageAddress()
        {
            RequireInUse();
            int address = _settings.DeviceAddress;
            if (address < 0 || address > 0xFFFF) throw new System.ArgumentOutOfRangeException("deviceAddress");
            return address;
        }

        private void RequireOpenBusAndSevenBits(int address)
        {
            if ((object)_bus != null && _bus.IsDisposed)
            {
                throw new System.IO.IOException("I2C bus " + _settings.BusId + " is disposed.");
            }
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
            if (!disposing || _disposed) return;
            _disposed = true;
            if ((object)_bus != null) _bus.Release(_settings.DeviceAddress);
            if (_ownsDriver) _driver.Dispose();
        }
    }
}
