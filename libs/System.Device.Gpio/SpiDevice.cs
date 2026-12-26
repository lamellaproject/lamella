// Lamella System.Device.Spi -- the dotnet/iot SPI API, in the System.Device.Gpio assembly.
using Lamella.Hardware;

namespace System.Device.Spi
{
    /// <summary>The communications channel to a device on a SPI bus.</summary>
    /// <remarks>The transfers on a bus run one after another, whichever threads ask for them. A pin-change callback
    /// runs on a thread of its own, so it waits for the bus too.</remarks>
    public abstract class SpiDevice : System.IDisposable
    {
        /// <summary>Initializes the base class.</summary>
        protected SpiDevice()
        {
        }

        /// <summary>The connection settings of the device. The settings are immutable after
        /// the device is created, so the returned object is a clone.</summary>
        public abstract SpiConnectionSettings ConnectionSettings { get; }

        /// <summary>Reads data from the SPI device, filling <paramref name="buffer"/>.</summary>
        public abstract void Read(System.Span<byte> buffer);

        /// <summary>Reads a byte from the SPI device.</summary>
        public virtual byte ReadByte()
        {
            byte[] buffer = new byte[1];
            Read(new System.Span<byte>(buffer));
            return buffer[0];
        }

        /// <summary>Writes <paramref name="buffer"/> to the SPI device.</summary>
        public abstract void Write(System.ReadOnlySpan<byte> buffer);

        /// <summary>Writes a byte to the SPI device.</summary>
        public virtual void WriteByte(byte value)
        {
            byte[] buffer = new byte[1];
            buffer[0] = value;
            Write(new System.ReadOnlySpan<byte>(buffer));
        }

        /// <summary>Writes and reads data as one full-duplex operation: every written word
        /// clocks a word in. The buffers must be the same length.</summary>
        public abstract void TransferFullDuplex(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer);

        /// <summary>Creates a communications channel to the device described by
        /// <paramref name="settings"/>, over the driver the board bound for
        /// <see cref="SpiConnectionSettings.BusId"/>, with a private copy of the settings. The
        /// driver is shared by every device on the bus, so disposing this device does not dispose
        /// it.</summary>
        /// <remarks>
        /// <para>Each device keeps its own chip select, mode and clock: before a transfer that follows
        /// another device's, the device applies its own settings to the shared driver, and it holds
        /// the bus from then until its chip select is released, so two threads' transfers never
        /// interleave. Creating the device applies its settings once, which drives its chip select
        /// idle before any other device's transfer. Settings that the chip cannot make, such as a
        /// clock that is not above zero or frames that are not 8 bits long, are refused then, with an
        /// <see cref="System.ArgumentException"/>.</para>
        /// <para>A bus the board does not have, or any bus of a program built for no board, and a
        /// <see cref="SpiConnectionSettings.ChipSelectLine"/> that is neither -1 nor one of the bus's
        /// chip selects, are refused at the device's first transfer with an
        /// <see cref="System.IO.IOException"/> that says which, as dotnet/iot's Linux device refuses
        /// them when it opens <c>/dev/spidev</c><i>B</i>.<i>C</i> at its first transfer. A
        /// <see cref="SpiConnectionSettings.Mode"/> that is none of the four is refused at that point
        /// too, with an <see cref="System.ArgumentException"/>.</para>
        /// </remarks>
        public static SpiDevice Create(SpiConnectionSettings settings)
        {
            if ((object)settings == null) throw new System.ArgumentNullException("settings");
            return new DriverSpiDevice(settings.Clone(), Buses.FindSpi(settings.BusId), false);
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

    internal sealed class DriverSpiDevice : SpiDevice
    {
        private readonly SpiConnectionSettings _settings;
        private readonly SpiDriver _driver;
        private readonly bool _ownsDriver;
        private readonly bool _usable;
        private readonly byte[] _oneOut;
        private readonly byte[] _oneIn;
        private readonly byte[] _none;

        internal DriverSpiDevice(SpiConnectionSettings settings, SpiDriver driver, bool ownsDriver)
        {
            _settings = settings;
            _driver = driver;
            _ownsDriver = ownsDriver;
            _oneOut = new byte[1];
            _oneIn = new byte[1];
            _none = new byte[0];
            _usable = (object)driver != null && HasLine() && settings.Mode >= SpiMode.Mode0 && settings.Mode <= SpiMode.Mode3;
            if (_usable)
            {
                EnterBus();
                try
                {
                    Apply();
                }
                finally
                {
                    ExitBus();
                }
            }
        }

        public override SpiConnectionSettings ConnectionSettings
        {
            get { return _settings.Clone(); }
        }

        internal uint NativeBusIdentity
        {
            get { return (object)_driver == null ? 0u : _driver.NativeBusIdentity; }
        }

        public override void Read(System.Span<byte> buffer)
        {
            Transfer(new System.ReadOnlySpan<byte>(_none), buffer, buffer.Length);
        }

        public override byte ReadByte()
        {
            RefuseUnlessUsable();
            int status;
            byte value;
            EnterBus();
            try
            {
                status = Run(new System.ReadOnlySpan<byte>(_none), new System.Span<byte>(_oneIn), 1);
                value = _oneIn[0];
            }
            finally
            {
                ExitBus();
            }
            Check(status);
            return value;
        }

        public override void Write(System.ReadOnlySpan<byte> buffer)
        {
            Transfer(buffer, new System.Span<byte>(_none), buffer.Length);
        }

        public override void WriteByte(byte value)
        {
            RefuseUnlessUsable();
            int status;
            EnterBus();
            try
            {
                _oneOut[0] = value;
                status = Run(new System.ReadOnlySpan<byte>(_oneOut), new System.Span<byte>(_none), 1);
            }
            finally
            {
                ExitBus();
            }
            Check(status);
        }

        public override void TransferFullDuplex(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer)
        {
            RefuseUnlessUsable();
            if (writeBuffer.Length != readBuffer.Length)
            {
                throw new System.ArgumentException("The write and read buffers must be the same length.");
            }
            Transfer(writeBuffer, readBuffer, writeBuffer.Length);
        }

        private void Transfer(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer, int count)
        {
            RefuseUnlessUsable();
            int status;
            EnterBus();
            try
            {
                status = Run(writeBuffer, readBuffer, count);
            }
            finally
            {
                ExitBus();
            }
            Check(status);
        }

        private int Run(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer, int count)
        {
            Apply();
            _driver.SetChipSelect(true);
            try
            {
                return _driver.TransferFullDuplex(writeBuffer, readBuffer, count);
            }
            finally
            {
                _driver.SetChipSelect(false);
            }
        }

        private void Check(int status)
        {
            if (status == 0) return;
            throw new System.IO.IOException("SPI transfer failed on bus " + _settings.BusId + " (status " + status + ").");
        }

        private void Apply()
        {
            if ((object)_driver.ConfiguredFor == (object)this) return;
            _driver.ConfiguredFor = null;
            _driver.Configure(_settings);
            _driver.ConfiguredFor = this;
        }

        private void RefuseUnlessUsable()
        {
            if (_usable) return;
            if ((object)_driver == null) throw new System.IO.IOException(Buses.MissingSpi(_settings.BusId));
            if (!HasLine()) throw new System.IO.IOException(NotAChipSelect());
            throw new System.ArgumentException("Invalid SPI mode.", "mode");
        }

        private bool HasLine()
        {
            int line = _settings.ChipSelectLine;
            return line == -1 || (line >= 0 && line < _driver.ChipSelectCount);
        }

        private string NotAChipSelect()
        {
            string text = "ChipSelectLine " + _settings.ChipSelectLine.ToString()
                + " is not a chip select of SPI bus " + _settings.BusId.ToString();
            int count = _driver.ChipSelectCount;
            if (count <= 0)
            {
                return text + ", which has none: -1 is the only line";
            }
            text = text + ":";
            for (int line = 0; line < count; line++)
            {
                text = text + " line " + line.ToString() + " is GPIO " + _driver.GetChipSelectPin(line).ToString() + ",";
            }
            return text + " and -1 is none";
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

        protected override void Dispose(bool disposing)
        {
            if (!disposing || (object)_driver == null) return;
            if (_ownsDriver)
            {
                _driver.Dispose();
                return;
            }
            if ((object)_driver.ConfiguredFor == (object)this) _driver.ConfiguredFor = null;
        }
    }
}
