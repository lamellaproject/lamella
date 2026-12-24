// The descriptor an ESP32-C6 I2C driver consumes: one binding's resolved values, exactly
namespace Lamella.Boards
{
    internal sealed class Esp32C6I2cBinding
    {
        /// <summary>The bound I2C controller's base address.</summary>
        public readonly uint I2cBase;
        /// <summary>The controller's PCR register for its bus clock and its reset.</summary>
        public readonly uint PcrConf;
        /// <summary>The controller's PCR register for its function clock.</summary>
        public readonly uint PcrSclkConf;
        /// <summary>The GPIO line that carries the bus's data.</summary>
        public readonly uint Sda;
        /// <summary>The GPIO line that carries the bus's clock.</summary>
        public readonly uint Scl;

        public Esp32C6I2cBinding(uint i2cBase, uint pcrConf, uint pcrSclkConf, uint sda, uint scl)
        {
            I2cBase = i2cBase;
            PcrConf = pcrConf;
            PcrSclkConf = pcrSclkConf;
            Sda = sda;
            Scl = scl;
        }
    }
}
