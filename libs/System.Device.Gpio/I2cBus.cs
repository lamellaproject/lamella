// Lamella System.Device.I2c -- the dotnet/iot I2C API, in the System.Device.Gpio assembly.
using Lamella.Hardware;

namespace System.Device.I2c
{
    /// <summary>An I2C bus communication channel that hands out per-device channels.</summary>
    public abstract class I2cBus : System.IDisposable
    {
        /// <summary>Initializes the base class.</summary>
        protected I2cBus()
        {
        }

        /// <summary>Creates a communication channel to the device at 7-bit
        /// <paramref name="deviceAddress"/> on this bus.</summary>
        /// <exception cref="System.ArgumentException">The bus has a device at this address already, which is neither
        /// removed nor disposed.</exception>
        /// <exception cref="System.ObjectDisposedException">The bus is disposed.</exception>
        public abstract I2cDevice CreateDevice(int deviceAddress);

        /// <summary>Removes the device at <paramref name="deviceAddress"/> from this bus,
        /// releasing the address for a later <see cref="CreateDevice"/>. Disposing the device releases it too.</summary>
        /// <exception cref="System.ArgumentException">The bus has no device at this address.</exception>
        public abstract void RemoveDevice(int deviceAddress);

        /// <summary>Creates a bus channel for <paramref name="busId"/>, over the driver of that bus
        /// on the board the program was built for. Devices created from the bus share it.</summary>
        /// <exception cref="System.IO.IOException">The board has no such bus, or the program was
        /// built for no board.</exception>
        public static I2cBus Create(int busId)
        {
            return new DriverI2cBus(busId, Open(busId), false);
        }

        internal static I2cDriver Open(int busId)
        {
            I2cDriver driver = Buses.FindI2c(busId);
            if ((object)driver == null) throw new System.IO.IOException(Buses.MissingI2c(busId));
            return driver;
        }

        /// <summary>Disposes this instance. The devices that the bus made transfer no more.</summary>
        public void Dispose()
        {
            Dispose(true);
        }

        /// <summary>Disposes this instance.</summary>
        protected virtual void Dispose(bool disposing)
        {
        }
    }

    internal sealed class DriverI2cBus : I2cBus
    {
        private readonly int _busId;
        private readonly I2cDriver _driver;
        private readonly bool _ownsDriver;
        private readonly bool[] _claimed;
        private bool _disposed;

        internal DriverI2cBus(int busId, I2cDriver driver, bool ownsDriver)
        {
            _busId = busId;
            _driver = driver;
            _ownsDriver = ownsDriver;
            _claimed = new bool[128];
        }

        /// <summary>Whether the bus is disposed, so that its devices transfer no more.</summary>
        internal bool IsDisposed
        {
            get { return _disposed; }
        }

        /// <summary>Releases the address of a device that is disposed.</summary>
        internal void Release(int deviceAddress)
        {
            _claimed[deviceAddress] = false;
        }

        public override I2cDevice CreateDevice(int deviceAddress)
        {
            if (_disposed) throw new System.ObjectDisposedException("I2cBus", "I2C bus " + _busId + " is disposed.");
            if (deviceAddress < 0 || deviceAddress > 127)
            {
                throw new System.ArgumentOutOfRangeException("deviceAddress");
            }
            if (_claimed[deviceAddress])
            {
                throw new System.ArgumentException(
                    "address 0x" + deviceAddress.ToString("X2") + " already has a device on bus " + _busId, "deviceAddress");
            }
            _claimed[deviceAddress] = true;
            return new DriverI2cDevice(new I2cConnectionSettings(_busId, deviceAddress), _driver, false, this);
        }

        public override void RemoveDevice(int deviceAddress)
        {
            if (deviceAddress < 0 || deviceAddress > 127 || !_claimed[deviceAddress])
            {
                throw new System.ArgumentException(
                    "no device at address " + deviceAddress + " on bus " + _busId, "deviceAddress");
            }
            _claimed[deviceAddress] = false;
        }

        protected override void Dispose(bool disposing)
        {
            if (!disposing || _disposed) return;
            _disposed = true;
            System.Array.Clear(_claimed, 0, _claimed.Length);
            if (_ownsDriver) _driver.Dispose();
        }
    }
}
