// Lamella.Hardware -- the ESP32-C6's drivers, constructed from the board's bus table, in the esp32c6 build of System.Device.Gpio.
using Lamella.Boards;
using System.Device.Gpio;

namespace Lamella.Hardware
{
    /// <summary>Constructs the ESP32-C6 drivers a board's bus table names.</summary>
    internal sealed class BoardDrivers
    {
        private BoardDrivers() { }

        /// <summary>The family whose drivers this build carries.</summary>
        internal const string Family = "esp32c6";

        /// <summary>I2C bus <paramref name="bus"/>'s driver, or null when the image carries no table or
        /// the board has no such bus.</summary>
        internal static I2cDriver CreateI2c(int bus)
        {
            int length = BoardBuses.Length(BoardBuses.I2c, bus);
            if (length <= 0) return null;
            Expect("I2C bus " + bus.ToString(), length, 5);
            return new Esp32C6I2cDriver(new Esp32C6I2cBinding(
                BoardBuses.Word(BoardBuses.I2c, bus, 0), BoardBuses.Word(BoardBuses.I2c, bus, 1),
                BoardBuses.Word(BoardBuses.I2c, bus, 2), BoardBuses.Word(BoardBuses.I2c, bus, 3),
                BoardBuses.Word(BoardBuses.I2c, bus, 4)));
        }

        /// <summary>SPI bus <paramref name="bus"/>'s driver, or null when the image carries no table or
        /// the board has no such bus.</summary>
        internal static SpiDriver CreateSpi(int bus)
        {
            int length = BoardBuses.Length(BoardBuses.Spi, bus);
            if (length <= 0) return null;
            int selects = length > 7 ? (int)BoardBuses.Word(BoardBuses.Spi, bus, 7) : 0;
            Expect("SPI bus " + bus.ToString(), length, 8 + selects);
            int[] pins = new int[selects];
            for (int select = 0; select < selects; select++)
            {
                pins[select] = (int)BoardBuses.Word(BoardBuses.Spi, bus, 8 + select);
            }
            return new Esp32C6SpiDriver(new Esp32C6SpiBinding(
                BoardBuses.Word(BoardBuses.Spi, bus, 0), BoardBuses.Word(BoardBuses.Spi, bus, 1),
                BoardBuses.Word(BoardBuses.Spi, bus, 2), BoardBuses.Word(BoardBuses.Spi, bus, 3),
                BoardBuses.Word(BoardBuses.Spi, bus, 4), BoardBuses.Word(BoardBuses.Spi, bus, 5),
                BoardBuses.Word(BoardBuses.Spi, bus, 6), pins));
        }

        /// <summary>Whether this build constructs a driver for bus <paramref name="bus"/> of
        /// <paramref name="kind"/>: whether the image carries a table and it names that bus.</summary>
        internal static bool Serves(int kind, int bus)
        {
            return BoardBuses.Length(kind, bus) > 0;
        }

        /// <summary>The GPIO controller's driver, or null when the image carries no table or the board
        /// has no controller.</summary>
        internal static GpioDriver CreateGpio()
        {
            int length = BoardBuses.Length(BoardBuses.Gpio, 0);
            if (length <= 0) return null;
            Expect("the GPIO controller", length, 2);
            return new Esp32C6GpioDriver(BoardBuses.Word(BoardBuses.Gpio, 0, 0), BoardBuses.Word(BoardBuses.Gpio, 0, 1));
        }

        /// <summary>Why bus <paramref name="bus"/> of <paramref name="kind"/> has no driver, as the
        /// image's bus table says.</summary>
        internal static string Describe(int kind, int bus)
        {
            return BoardTableReport.Describe(kind, bus);
        }

        private static void Expect(string bus, int length, int expected)
        {
            if (length == expected) return;
            throw new System.IO.IOException("the image's bus table gives " + bus + " " + length.ToString()
                + " words, and this build's " + Family + " driver for it takes " + expected.ToString());
        }
    }
}
