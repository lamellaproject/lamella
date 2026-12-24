// The descriptor an ESP32-C6 SPI driver consumes: one binding's resolved values, exactly
namespace Lamella.Boards
{
    internal sealed class Esp32C6SpiBinding
    {
        /// <summary>The bound SPI controller's base address.</summary>
        public readonly uint SpiBase;
        /// <summary>The controller's PCR register for its bus clock and its reset.</summary>
        public readonly uint PcrConf;
        /// <summary>The controller's PCR register for its module clock.</summary>
        public readonly uint PcrClkmConf;
        /// <summary>The GPIO line that carries the bus's clock.</summary>
        public readonly uint Sck;
        /// <summary>The GPIO line that the controller sends on.</summary>
        public readonly uint Mosi;
        /// <summary>The GPIO line that the controller receives on.</summary>
        public readonly uint Miso;
        /// <summary>The rate of the module clock, the crystal's, which the driver divides.</summary>
        public readonly uint ModuleHz;
        /// <summary>The bus's chip selects, as GPIO numbers in line order: entry n is the pin
        /// <c>SpiConnectionSettings.ChipSelectLine</c> n selects, and entry 0 is the chip select the
        /// board names for this bus. Empty when the board names none.</summary>
        public readonly int[] ChipSelectPins;

        /// <param name="chipSelectPins">The bus's chip selects in line order; never null, and empty
        /// when the board names none.</param>
        public Esp32C6SpiBinding(uint spiBase, uint pcrConf, uint pcrClkmConf, uint sck, uint mosi, uint miso,
            uint moduleHz, int[] chipSelectPins)
        {
            SpiBase = spiBase;
            PcrConf = pcrConf;
            PcrClkmConf = pcrClkmConf;
            Sck = sck;
            Mosi = mosi;
            Miso = miso;
            ModuleHz = moduleHz;
            ChipSelectPins = chipSelectPins;
        }
    }
}
