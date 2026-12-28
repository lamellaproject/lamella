// Lamella.Hardware -- the board-populated driver table, in the System.Device.Gpio assembly.
using System.Device.Gpio;

namespace Lamella.Hardware
{
    /// <summary>Creates the SPI driver for a bus, on first use.</summary>
    internal delegate SpiDriver SpiDriverFactory();

    /// <summary>Creates the I2C driver for a bus, on first use.</summary>
    internal delegate I2cDriver I2cDriverFactory();

    /// <summary>Creates the GPIO driver, on first use.</summary>
    /// <remarks>Two threads that make their first controller at the same moment may each call it, and
    /// only one of the two drivers is used, so creating one must change nothing on the chip.</remarks>
    internal delegate GpioDriver GpioDriverFactory();

#if LAMELLA_SURFACE_FLOAT
    /// <summary>Creates output <paramref name="channel"/> of one PWM chip at
    /// <paramref name="frequency"/> and <paramref name="dutyCyclePercentage"/>, not yet started,
    /// for <see cref="System.Device.Pwm.PwmChannel.Create(int, int, int, double)"/>.</summary>
    /// <remarks>A factory refuses a channel its chip does not have with
    /// <see cref="System.ArgumentOutOfRangeException"/> for <c>channel</c>, a frequency or duty cycle
    /// outside what the channel can produce with <see cref="System.ArgumentOutOfRangeException"/> for
    /// <c>frequency</c> or <c>dutyCyclePercentage</c>, and a channel that is already open with
    /// <see cref="System.InvalidOperationException"/>. Disposing the channel it returned releases it,
    /// so the same channel can then be created again.</remarks>
    internal delegate System.Device.Pwm.PwmChannel PwmChannelFactory(int channel, int frequency, double dutyCyclePercentage);
#endif

    /// <summary>The board's map from bus id to the driver that serves it.
    /// <see cref="System.Device.Spi.SpiDevice.Create(System.Device.Spi.SpiConnectionSettings)"/> and
    /// its siblings resolve through here, so application code uses the standard factories and never
    /// names a driver. A bus comes from a factory a board's class binds, or else from the bus table
    /// of the board the program was built for, whose drivers the board's family build of this
    /// assembly carries.</summary>
    internal sealed class Buses
    {
        /// <summary>How many SPI buses and how many I2C buses the table holds: valid ids are 0 to
        /// <c>BusCount - 1</c>. A bus id is the number of the chip block that serves the bus, as
        /// SERCOM3 is I2C bus 3 and SPI1 is SPI bus 1, so a board on a chip whose bus blocks number
        /// past 7 needs this raised. The PWM chips are counted by the board's part instead, as
        /// <see cref="PwmChipCount"/>.</summary>
        public const int BusCount = 8;

        private Buses() { }

        private static readonly SpiDriverFactory[] _spiFactories = new SpiDriverFactory[BusCount];
        private static readonly SpiDriver[] _spiDrivers = new SpiDriver[BusCount];
        private static readonly I2cDriverFactory[] _i2cFactories = new I2cDriverFactory[BusCount];
        private static readonly I2cDriver[] _i2cDrivers = new I2cDriver[BusCount];
        private static readonly int[] _i2cRates = new int[BusCount];
        private static readonly int[] _i2cRunning = new int[BusCount];

        /// <summary>The rate an I2C bus runs at unless its board binds another: 100 kHz, the
        /// standard-mode rate every I2C device supports.</summary>
        public const int DefaultI2cBusHz = 100000;
        private static GpioDriverFactory _gpioFactory;
        private static volatile GpioDriver _gpioDriver;
#if LAMELLA_SURFACE_THREADS
        private static int _gpioTaken;
#endif
#if LAMELLA_SURFACE_FLOAT
        private static PwmChannelFactory[] _pwmFactories = new PwmChannelFactory[BusCount];
#endif

        /// <summary>Binds the factory that creates SPI bus <paramref name="busId"/>'s driver.
        /// Call it once per bus during board startup; the factory does not run until something
        /// first opens that bus.</summary>
        public static void BindSpi(int busId, SpiDriverFactory factory)
        {
            CheckBusId(busId);
            if ((object)factory == null) throw new System.ArgumentNullException("factory");
            if ((object)_spiFactories[busId] != null) throw AlreadyBound("SPI", "bus", busId);
            _spiFactories[busId] = factory;
        }

        /// <summary>Binds the factory that creates I2C bus <paramref name="busId"/>'s driver, which
        /// runs at <see cref="DefaultI2cBusHz"/>.</summary>
        public static void BindI2c(int busId, I2cDriverFactory factory)
        {
            BindI2c(busId, factory, DefaultI2cBusHz);
        }

        /// <summary>Binds the factory that creates I2C bus <paramref name="busId"/>'s driver, which
        /// runs at <paramref name="busHz"/>. The first use of the bus creates the driver and
        /// configures it at that rate, once, before any device sees it.</summary>
        /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="busHz"/> is not
        /// positive.</exception>
        public static void BindI2c(int busId, I2cDriverFactory factory, int busHz)
        {
            CheckBusId(busId);
            if ((object)factory == null) throw new System.ArgumentNullException("factory");
            if (busHz <= 0) throw new System.ArgumentOutOfRangeException("busHz");
            if ((object)_i2cFactories[busId] != null) throw AlreadyBound("I2C", "bus", busId);
            _i2cFactories[busId] = factory;
            _i2cRates[busId] = busHz;
        }

        /// <summary>Binds the factory that creates the GPIO driver. There is one GPIO controller
        /// per board, so this takes no id.</summary>
        public static void BindGpio(GpioDriverFactory factory)
        {
            if ((object)factory == null) throw new System.ArgumentNullException("factory");
            if ((object)_gpioFactory != null)
            {
                throw new System.InvalidOperationException(
                    "a GPIO driver is already bound, by the board's class or an earlier bind");
            }
            _gpioFactory = factory;
        }

#if LAMELLA_SURFACE_FLOAT
        /// <summary>How many PWM chips the board's part has, so a chip runs from 0 to
        /// <c>PwmChipCount - 1</c>. A chip is the chip's own number for the block it names, as PWM
        /// chip n is an RP2350's slice n, so how many there are is a fact of the part: an RP2350A's
        /// pins carry slices 0 to 7 and an RP2350B's 0 to 11. <see cref="BusCount"/> until a board's
        /// class states its part's with <see cref="SetPwmChipCount"/>.</summary>
        public static int PwmChipCount
        {
            get { return _pwmFactories.Length; }
        }

        /// <summary>States how many PWM chips the board's part has, the count the board's facts give.
        /// A board's class states it in its type initializer, before it binds a chip; stating the
        /// count already stated does nothing.</summary>
        /// <exception cref="System.InvalidOperationException">A chip is already bound under another
        /// count.</exception>
        public static void SetPwmChipCount(int count)
        {
            if (count == _pwmFactories.Length) return;
            if (AnyPwmBound())
            {
                throw new System.InvalidOperationException("a board's PWM chips are counted before any is bound");
            }
            _pwmFactories = new PwmChannelFactory[count];
        }

        /// <summary>Binds the factory that creates PWM chip <paramref name="chip"/>'s channels.
        /// Call it once per chip during board startup; the factory runs each time
        /// <see cref="System.Device.Pwm.PwmChannel.Create(int, int, int, double)"/> names the
        /// chip.</summary>
        public static void BindPwm(int chip, PwmChannelFactory factory)
        {
            CheckChip(chip);
            if ((object)factory == null) throw new System.ArgumentNullException("factory");
            if ((object)_pwmFactories[chip] != null) throw AlreadyBound("PWM", "chip", chip);
            _pwmFactories[chip] = factory;
        }
#endif

        /// <summary>Whether SPI bus <paramref name="busId"/> has a driver bound.</summary>
        public static bool IsSpiBound(int busId)
        {
            CheckBusId(busId);
            return (object)_spiFactories[busId] != null;
        }

        /// <summary>Whether I2C bus <paramref name="busId"/> has a driver bound.</summary>
        public static bool IsI2cBound(int busId)
        {
            CheckBusId(busId);
            return (object)_i2cFactories[busId] != null;
        }

        /// <summary>Whether a GPIO driver is bound.</summary>
        public static bool IsGpioBound()
        {
            return (object)_gpioFactory != null;
        }

#if LAMELLA_SURFACE_FLOAT
        /// <summary>Whether PWM chip <paramref name="chip"/> has a factory bound.</summary>
        public static bool IsPwmBound(int chip)
        {
            CheckChip(chip);
            return (object)_pwmFactories[chip] != null;
        }
#endif

        /// <summary>The SPI driver of bus <paramref name="busId"/>, bound or from the board's bus
        /// table, creating it on first use.</summary>
        /// <remarks>
        /// <para>THE SAME INSTANCE the standard factories use. One physical bus has one driver, and
        /// this caches it after the first call, so a device from
        /// <see cref="System.Device.Spi.SpiDevice.Create(System.Device.Spi.SpiConnectionSettings)"/>
        /// and a driver from here are the same object acting on the same registers.</para>
        /// <para>That guarantee is the reason this exists. Code doing bring-up or a self-test
        /// often needs BOTH the portable facade and a control that only the concrete driver exposes
        /// -- a loopback bit, a receive drain, the realized clock. Without this the only way to
        /// reach the driver is to construct a SECOND one over the same registers, which reads as
        /// working, leaves the facade talking to the first, and turns a self-test green while
        /// exercising nothing.</para>
        /// <para>Ordinary I/O should go through the facade. Reach for this when you need something
        /// the facade cannot express, and cast to the driver type your board bound.</para>
        /// </remarks>
        /// <exception cref="System.ArgumentOutOfRangeException">The bus id is out of range.</exception>
        /// <exception cref="System.InvalidOperationException">No driver is bound for that bus.</exception>
        public static SpiDriver ResolveSpi(int busId)
        {
            CheckBusId(busId);
            SpiDriver driver = FindSpi(busId);
            if ((object)driver == null) throw new System.InvalidOperationException(MissingSpi(busId));
            return driver;
        }

        /// <summary>The I2C driver of bus <paramref name="busId"/>, bound or from the board's bus
        /// table, creating it on first use and, unless the bus already runs, configuring it, once, at
        /// the rate its board bound, or <see cref="DefaultI2cBusHz"/> for a bus from the table.</summary>
        /// <remarks>The same instance the standard factories use; see
        /// <see cref="ResolveSpi"/> for why that guarantee is what makes this worth exposing.</remarks>
        /// <exception cref="System.ArgumentOutOfRangeException">The bus id is out of range.</exception>
        /// <exception cref="System.InvalidOperationException">No driver is bound for that bus.</exception>
        public static I2cDriver ResolveI2c(int busId)
        {
            CheckBusId(busId);
            I2cDriver driver = FindI2c(busId);
            if ((object)driver == null) throw new System.InvalidOperationException(MissingI2c(busId));
            return driver;
        }

        /// <summary>The GPIO driver, bound or from the board's bus table, creating it on first
        /// use.</summary>
        /// <remarks>The same instance <see cref="System.Device.Gpio.GpioController"/> uses; see
        /// <see cref="ResolveSpi"/> for why that guarantee is what makes this worth exposing.</remarks>
        /// <exception cref="System.InvalidOperationException">No GPIO driver is bound.</exception>
        public static GpioDriver ResolveGpio()
        {
            GpioDriver driver = FindGpio();
            if ((object)driver == null) throw new System.InvalidOperationException(MissingGpio());
            return driver;
        }

        /// <summary>SPI bus <paramref name="busId"/>'s driver, or null where there is none.</summary>
        internal static SpiDriver FindSpi(int busId)
        {
            if (busId < 0 || busId >= BusCount) return null;
            if ((object)_spiDrivers[busId] == null)
            {
#if LAMELLA_SURFACE_THREADS
                lock (_spiDrivers)
#endif
                {
                    if ((object)_spiDrivers[busId] == null) _spiDrivers[busId] = MakeSpi(busId);
                }
            }
            return _spiDrivers[busId];
        }

        private static SpiDriver MakeSpi(int busId)
        {
            SpiDriverFactory factory = _spiFactories[busId];
            if ((object)factory == null) return BoardDrivers.CreateSpi(busId);
            SpiDriver created = factory();
            if ((object)created == null) throw FactoryReturnedNull("SPI", "bus", busId);
            return created;
        }

        /// <summary>I2C bus <paramref name="busId"/>'s driver, configured, or null where there is
        /// none. A bus not yet running is brought up at the rate its board bound, or
        /// <see cref="DefaultI2cBusHz"/> for a bus from the board's bus table.</summary>
        internal static I2cDriver FindI2c(int busId)
        {
            I2cDriver driver = CreatedI2c(busId);
            if ((object)driver == null) return null;
            RunI2c(busId, (object)_i2cFactories[busId] != null ? _i2cRates[busId] : DefaultI2cBusHz);
            return driver;
        }

        /// <summary>I2C bus <paramref name="busId"/>'s driver, bound or from the board's bus table,
        /// created on first use and configured only when the bus first runs, or null where there is
        /// none.</summary>
        internal static I2cDriver CreatedI2c(int busId)
        {
            if (busId < 0 || busId >= BusCount) return null;
            if ((object)_i2cDrivers[busId] == null)
            {
#if LAMELLA_SURFACE_THREADS
                lock (_spiDrivers)
#endif
                {
                    if ((object)_i2cDrivers[busId] == null) _i2cDrivers[busId] = MakeI2c(busId);
                }
            }
            return _i2cDrivers[busId];
        }

        private static I2cDriver MakeI2c(int busId)
        {
            I2cDriverFactory factory = _i2cFactories[busId];
            if ((object)factory == null) return BoardDrivers.CreateI2c(busId);
            I2cDriver created = factory();
            if ((object)created == null) throw FactoryReturnedNull("I2C", "bus", busId);
            return created;
        }

        /// <summary>Brings I2C bus <paramref name="busId"/> up at <paramref name="busHz"/> unless it
        /// already runs, and answers the rate it runs at: <paramref name="busHz"/> where this call
        /// brought it up, the rate its first configuration set otherwise, and 0 where there is no
        /// such bus. A bus runs at one rate for the program's run.</summary>
        internal static int RunI2c(int busId, int busHz)
        {
            I2cDriver driver = CreatedI2c(busId);
            if ((object)driver == null) return 0;
            if (_i2cRunning[busId] == 0)
            {
#if LAMELLA_SURFACE_THREADS
                lock (_spiDrivers)
#endif
                {
                    if (_i2cRunning[busId] == 0)
                    {
                        driver.Configure(busHz);
                        _i2cRunning[busId] = busHz;
                    }
                }
            }
            return _i2cRunning[busId];
        }

        /// <summary>The GPIO controller's driver, or null where there is none.</summary>
        internal static GpioDriver FindGpio()
        {
            if ((object)_gpioDriver == null)
            {
                GpioDriver made = MakeGpio();
                if ((object)made == null) return null;
#if LAMELLA_SURFACE_THREADS
                if (System.Threading.Interlocked.Exchange(ref _gpioTaken, 1) == 0) _gpioDriver = made;
                while ((object)_gpioDriver == null) { }
#else
                _gpioDriver = made;
#endif
            }
            return _gpioDriver;
        }

        private static GpioDriver MakeGpio()
        {
            GpioDriver created;
            if ((object)_gpioFactory != null)
            {
                created = _gpioFactory();
                if ((object)created == null)
                {
                    throw new System.InvalidOperationException("the bound GPIO driver factory returned null");
                }
            }
            else
            {
                created = BoardDrivers.CreateGpio();
                if ((object)created == null) return null;
            }
            created.Outputs = new bool[created.PinCount];
            return created;
        }

        /// <summary>Whether I2C bus <paramref name="busId"/> has a driver, bound or from the board's
        /// bus table: whether the I2C lookup finds one. Creates nothing.</summary>
        internal static bool ServesI2c(int busId)
        {
            if (busId < 0 || busId >= BusCount) return false;
            return (object)_i2cDrivers[busId] != null || (object)_i2cFactories[busId] != null
                || BoardDrivers.Serves(BoardBuses.I2c, busId);
        }

        /// <summary>Whether SPI bus <paramref name="busId"/> has a driver, bound or from the board's
        /// bus table: whether the SPI lookup finds one. Creates nothing.</summary>
        internal static bool ServesSpi(int busId)
        {
            if (busId < 0 || busId >= BusCount) return false;
            return (object)_spiDrivers[busId] != null || (object)_spiFactories[busId] != null
                || BoardDrivers.Serves(BoardBuses.Spi, busId);
        }

        /// <summary>Why SPI bus <paramref name="busId"/> has no driver.</summary>
        internal static string MissingSpi(int busId)
        {
            return NotBoundMessage("SPI", "bus", "buses", busId, _spiFactories, BoardBuses.Spi);
        }

        /// <summary>Why I2C bus <paramref name="busId"/> has no driver.</summary>
        internal static string MissingI2c(int busId)
        {
            return NotBoundMessage("I2C", "bus", "buses", busId, _i2cFactories, BoardBuses.I2c);
        }

        /// <summary>Why there is no GPIO driver.</summary>
        internal static string MissingGpio()
        {
            return "no GPIO driver is bound" + (AnythingBound()
                ? "; this board binds no GPIO controller"
                : "; " + BoardDrivers.Describe(BoardBuses.Gpio, 0));
        }

#if LAMELLA_SURFACE_FLOAT
        /// <summary>A new channel from the factory bound for <paramref name="chip"/>, set to
        /// <paramref name="frequency"/> and <paramref name="dutyCyclePercentage"/> and not yet
        /// started. Nothing is cached: every call runs the factory.</summary>
        internal static System.Device.Pwm.PwmChannel CreatePwmChannel(int chip, int channel, int frequency, double dutyCyclePercentage)
        {
            CheckChip(chip);
            PwmChannelFactory factory = _pwmFactories[chip];
            if ((object)factory == null) throw NotBound("PWM", "chip", "chips", chip, _pwmFactories);
            System.Device.Pwm.PwmChannel created = factory(channel, frequency, dutyCyclePercentage);
            if ((object)created == null) throw FactoryReturnedNull("PWM", "chip", chip);
            return created;
        }

        private static void CheckChip(int chip)
        {
            if (chip < 0 || chip >= _pwmFactories.Length)
            {
                throw new System.ArgumentOutOfRangeException("chip");
            }
        }

        /// <summary>Whether a factory is bound for any PWM chip.</summary>
        private static bool AnyPwmBound()
        {
            for (int chip = 0; chip < _pwmFactories.Length; chip++)
            {
                if ((object)_pwmFactories[chip] != null) return true;
            }
            return false;
        }
#endif

        private static void CheckBusId(int busId)
        {
            if (busId < 0 || busId >= BusCount)
            {
                throw new System.ArgumentOutOfRangeException("busId");
            }
        }

        private static System.Exception NotBound(string kind, string unit, string units, int id, object[] table)
        {
            return new System.InvalidOperationException(NotBoundMessage(kind, unit, units, id, table, 0));
        }

        private static string NotBoundMessage(string kind, string unit, string units, int id, object[] table, int tableKind)
        {
            string message = "no " + kind + " driver is bound for " + unit + " " + id.ToString();
            string listed = null;
            int count = 0;
            for (int candidate = 0; candidate < table.Length; candidate++)
            {
                if (table[candidate] == null) continue;
                listed = count == 0 ? candidate.ToString() : listed + ", " + candidate.ToString();
                count++;
            }
            if (count == 1)
            {
                message += "; this board binds " + kind + " " + unit + " " + listed;
                if (kind == "I2C" && id == 1)
                {
                    message += ", and a Raspberry Pi's header bus 1 is bus " + listed + " here";
                }
            }
            else if (count > 1)
            {
                message += "; this board binds " + kind + " " + units + " " + listed;
            }
            else if (AnythingBound())
            {
                message += "; this board binds no " + kind + " " + unit;
            }
            else if (tableKind != 0)
            {
                message += "; " + BoardDrivers.Describe(tableKind, id);
            }
            else
            {
                message += NothingBound;
            }
            return message;
        }

        private const string NothingBound =
            ", and no bus is bound at all: construct the board the program was built for before"
            + " opening a bus, new Lamella.Hardware.TargetBoard(), which binds its buses";

        /// <summary>Whether anything at all is bound, which separates a board that has no bus of
        /// one kind from a program that no board has armed.</summary>
        private static bool AnythingBound()
        {
            if ((object)_gpioFactory != null) return true;
            for (int index = 0; index < BusCount; index++)
            {
                if ((object)_spiFactories[index] != null || (object)_i2cFactories[index] != null) return true;
            }
#if LAMELLA_SURFACE_FLOAT
            if (AnyPwmBound()) return true;
#endif
            return false;
        }

        private static System.Exception FactoryReturnedNull(string kind, string unit, int id)
        {
            return new System.InvalidOperationException(
                "the bound " + kind + " driver factory for " + unit + " " + id.ToString() + " returned null");
        }

        private static System.Exception AlreadyBound(string kind, string unit, int id)
        {
            return new System.InvalidOperationException(
                kind + " " + unit + " " + id.ToString() + " is already bound, by the board's class or"
                + " an earlier bind");
        }
    }
}
