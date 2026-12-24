// Lamella System.Device.Spi -- the dotnet/iot SPI API, in the System.Device.Gpio assembly.
namespace System.Device.Spi
{
    /// <summary>The connection settings of a device on a SPI bus.</summary>
    public sealed class SpiConnectionSettings
    {
        private int _busId;
        private int _chipSelectLine;
        private System.Device.Gpio.PinValue _chipSelectLineActiveState;
        private int _clockFrequency;
        private int _dataBitLength;
        private DataFlow _dataFlow;
        private SpiMode _mode;

        /// <summary>Initializes a new instance of the settings for the device on
        /// <paramref name="busId"/> using <paramref name="chipSelectLine"/> as the
        /// chip-select line.</summary>
        /// <param name="busId">The bus ID the device is connected to.</param>
        /// <param name="chipSelectLine">The chip-select line, or -1, the default, for none: the
        /// driver then drives no select, and selecting the device is the caller's.</param>
        public SpiConnectionSettings(int busId, int chipSelectLine = -1)
        {
            _busId = busId;
            _chipSelectLine = chipSelectLine;
            _chipSelectLineActiveState = System.Device.Gpio.PinValue.Low;
            _clockFrequency = 500000;
            _dataBitLength = 8;
            _dataFlow = DataFlow.MsbFirst;
            _mode = SpiMode.Mode0;
        }

        /// <summary>The bus ID the device is connected to.</summary>
        public int BusId
        {
            get { return _busId; }
            set { _busId = value; }
        }

        /// <summary>The chip select line used on the bus: an index into the bus's chip selects, 0
        /// being the first the board names, or -1 if not used, when the driver drives no select and
        /// selecting the device is the caller's. A line that is neither is refused with an
        /// <see cref="System.IO.IOException"/> at the device's first transfer, as on Linux.</summary>
        public int ChipSelectLine
        {
            get { return _chipSelectLine; }
            set { _chipSelectLine = value; }
        }

        /// <summary>Which value on the chip select pin means "active". Low by default.</summary>
        public System.Device.Gpio.PinValue ChipSelectLineActiveState
        {
            get { return _chipSelectLineActiveState; }
            set { _chipSelectLineActiveState = value; }
        }

        /// <summary>The frequency, in hertz, at which data is transferred. 500,000 by
        /// default.</summary>
        public int ClockFrequency
        {
            get { return _clockFrequency; }
            set { _clockFrequency = value; }
        }

        /// <summary>The word length, in bits, of the data transferred. 8 by default.</summary>
        public int DataBitLength
        {
            get { return _dataBitLength; }
            set { _dataBitLength = value; }
        }

        /// <summary>The order in which bits are transferred on the bus. The most significant bit
        /// first by default.</summary>
        public DataFlow DataFlow
        {
            get { return _dataFlow; }
            set { _dataFlow = value; }
        }

        /// <summary>The SPI mode (clock polarity and phase) being used. Mode 0 by default.</summary>
        public SpiMode Mode
        {
            get { return _mode; }
            set { _mode = value; }
        }

        internal SpiConnectionSettings Clone()
        {
            SpiConnectionSettings copy = new SpiConnectionSettings(_busId, _chipSelectLine);
            copy._chipSelectLineActiveState = _chipSelectLineActiveState;
            copy._clockFrequency = _clockFrequency;
            copy._dataBitLength = _dataBitLength;
            copy._dataFlow = _dataFlow;
            copy._mode = _mode;
            return copy;
        }
    }
}
