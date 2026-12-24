// A Lamella.Hardware.SpiDriver for the ESP32-C6's general-purpose SPI controller, as the bus's master, over Lamella.Hardware.Mmio.
using System;
using System.Device.Gpio;
using System.Device.Spi;
using Lamella.Boards;
using Lamella.Generated;
using Lamella.Hardware;

internal sealed class Esp32C6SpiDriver : SpiDriver
{
    readonly uint _cmd;
    readonly uint _length;
    readonly uint _dmaConf;
    readonly uint _intClr;
    readonly uint _intRaw;
    readonly uint _buffer;
    readonly Esp32C6SpiBinding _binding;

    int _select;
    bool _selectActiveHigh;
    int _actualHz;
    int _polls;
    bool _up;

    const int BufferBytes = (int)Esp32c6SpiLayout.BUFFER_BYTES;

    const int Ok = 0;
    const int OtherError = 3;

    /// <summary>Binds the driver to one controller and its pins; no hardware is touched until
    /// <see cref="Configure"/>.</summary>
    internal Esp32C6SpiDriver(Esp32C6SpiBinding binding)
    {
        _binding = binding;
        uint spi = binding.SpiBase;
        _cmd = spi + Esp32c6SpiLayout.CMD_OFF;
        _length = spi + Esp32c6SpiLayout.MS_DLEN_OFF;
        _dmaConf = spi + Esp32c6SpiLayout.DMA_CONF_OFF;
        _intClr = spi + Esp32c6SpiLayout.DMA_INT_CLR_OFF;
        _intRaw = spi + Esp32c6SpiLayout.DMA_INT_RAW_OFF;
        _buffer = spi + Esp32c6SpiLayout.W0_OFF;
        _select = -1;
    }

    /// <summary>Brings the controller up as the bus's master for <paramref name="settings"/>: their mode,
    /// their bit order, and the fastest clock that is not above their rate, or the slowest one where every
    /// clock is above it. The chip select they name becomes an output at its idle level.</summary>
    /// <exception cref="System.ArgumentException">The frames are not 8 bits long, the clock is not above
    /// zero, or the mode is none of the four.</exception>
    public override void Configure(SpiConnectionSettings settings)
    {
        SpiMode mode = settings.Mode;
        if (settings.DataBitLength != 8) throw new ArgumentException("this driver speaks 8-bit frames");
        if (settings.ClockFrequency <= 0) throw new ArgumentException("the SPI clock must be above zero");
        if (mode < SpiMode.Mode0 || mode > SpiMode.Mode3) throw new ArgumentException("Invalid SPI mode.", "mode");
        int line = settings.ChipSelectLine;
        _select = line >= 0 ? _binding.ChipSelectPins[line] : -1;
        _selectActiveHigh = settings.ChipSelectLineActiveState == PinValue.High;

        uint spi = _binding.SpiBase;
        if (!_up)
        {
            Mmio.Write32(_binding.PcrClkmConf, Esp32c6PcrLayout.SPI2_CLKM_CONF_CLKM_EN
                | (Esp32c6PcrLayout.SPI2_CLKM_SEL_XTAL << (int)Esp32c6PcrLayout.SPI2_CLKM_CONF_CLKM_SEL_LSB));
            Mmio.Write32(_binding.PcrConf, Esp32c6PcrLayout.SPI2_CONF_CLK_EN | Esp32c6PcrLayout.SPI2_CONF_RST_EN);
            Mmio.Write32(_binding.PcrConf, Esp32c6PcrLayout.SPI2_CONF_CLK_EN);
            _up = true;
        }

        bool idleHigh = mode == SpiMode.Mode2 || mode == SpiMode.Mode3;
        bool otherEdge = mode == SpiMode.Mode1 || mode == SpiMode.Mode2;
        uint order = settings.DataFlow == DataFlow.LsbFirst ? Esp32c6SpiLayout.LSB_FIRST : 0u;
        Mmio.Write32(spi + Esp32c6SpiLayout.SLAVE_OFF, 0u);
        Mmio.Write32(spi + Esp32c6SpiLayout.USER_OFF, Esp32c6SpiLayout.USER_DOUTDIN | Esp32c6SpiLayout.USER_USR_MOSI
            | Esp32c6SpiLayout.USER_USR_MISO | (otherEdge ? Esp32c6SpiLayout.USER_CK_OUT_EDGE : 0u));
        Mmio.Write32(spi + Esp32c6SpiLayout.CTRL_OFF, Esp32c6SpiLayout.CTRL_Q_POL | Esp32c6SpiLayout.CTRL_D_POL
            | Esp32c6SpiLayout.CTRL_HOLD_POL | Esp32c6SpiLayout.CTRL_WP_POL
            | (order << (int)Esp32c6SpiLayout.CTRL_RD_BIT_ORDER_LSB) | (order << (int)Esp32c6SpiLayout.CTRL_WR_BIT_ORDER_LSB));
        Mmio.Write32(spi + Esp32c6SpiLayout.MISC_OFF,
            Esp32c6SpiLayout.MISC_CS_DIS | (idleHigh ? Esp32c6SpiLayout.MISC_CK_IDLE_EDGE : 0u));
        Mmio.Write32(spi + Esp32c6SpiLayout.CLOCK_OFF, Clock(settings.ClockFrequency));
        Update();

        Drive(_binding.Sck, Esp32c6GpioLayout.SIG_FSPICLK);
        Drive(_binding.Mosi, Esp32c6GpioLayout.SIG_FSPID);
        uint matrix = Esp32c6Instances.GPIO_BASE;
        Mmio.Write32(matrix + Esp32c6GpioLayout.ENABLE_W1TC_OFF, 1u << (int)_binding.Miso);
        Mmio.Write32(matrix + Esp32c6GpioLayout.FUNC0_OUT_SEL_CFG_OFF + _binding.Miso * Esp32c6GpioLayout.STRIDE,
            Esp32c6GpioLayout.SIG_GPIO_OUT);
        Mmio.Write32(matrix + Esp32c6GpioLayout.FUNC0_IN_SEL_CFG_OFF + Esp32c6GpioLayout.SIG_FSPIQ * Esp32c6GpioLayout.STRIDE,
            _binding.Miso | Esp32c6GpioLayout.FUNC0_IN_SEL_CFG_SEL);
        Mmio.Write32(Mux(_binding.Miso), Gpio);

        if (_select >= 0)
        {
            SetChipSelect(false);
            Drive((uint)_select, Esp32c6GpioLayout.SIG_GPIO_OUT);
            Mmio.Write32(matrix + Esp32c6GpioLayout.ENABLE_W1TS_OFF, 1u << _select);
        }
    }

    const uint Gpio = (1u << (int)Esp32c6IoMuxLayout.GPIO0_MCU_SEL_LSB)
        | (Esp32c6IoMuxLayout.FUN_DRV_DEFAULT << (int)Esp32c6IoMuxLayout.GPIO0_FUN_DRV_LSB)
        | Esp32c6IoMuxLayout.GPIO0_FUN_IE;

    static uint Mux(uint pin)
    {
        return Esp32c6Instances.IO_MUX_BASE + Esp32c6IoMuxLayout.GPIO0_OFF + pin * Esp32c6IoMuxLayout.GPIO_STRIDE;
    }

    static void Drive(uint pin, uint signal)
    {
        uint matrix = Esp32c6Instances.GPIO_BASE;
        uint pad = matrix + Esp32c6GpioLayout.PIN0_OFF + pin * Esp32c6GpioLayout.STRIDE;
        Mmio.Write32(matrix + Esp32c6GpioLayout.FUNC0_OUT_SEL_CFG_OFF + pin * Esp32c6GpioLayout.STRIDE, signal);
        Mmio.Write32(pad, Mmio.Read32(pad) & ~Esp32c6GpioLayout.PIN0_PAD_DRIVER);
        Mmio.Write32(Mux(pin), Gpio);
    }

    uint Clock(int hz)
    {
        uint module = _binding.ModuleHz;
        uint needed = (uint)hz >= module ? 1u : (module + (uint)hz - 1u) / (uint)hz;
        uint divisor = 1u;
        uint register = Esp32c6SpiLayout.CLOCK_CLK_EQU_SYSCLK;
        if (needed > 1u)
        {
            divisor = 0u;
            for (uint pre = 1u; pre <= 16u; pre++)
            {
                uint count = (needed + pre - 1u) / pre;
                if (count < 2u) count = 2u;
                if (count > 64u)
                {
                    if (pre < 16u || divisor != 0u) continue;
                    count = 64u;
                }
                if (divisor != 0u && pre * count >= divisor) continue;
                divisor = pre * count;
                uint half = count / 2u;
                register = ((pre - 1u) << (int)Esp32c6SpiLayout.CLOCK_CLKDIV_PRE_LSB)
                    | ((count - 1u) << (int)Esp32c6SpiLayout.CLOCK_CLKCNT_N_LSB)
                    | ((half - 1u) << (int)Esp32c6SpiLayout.CLOCK_CLKCNT_H_LSB)
                    | ((count - 1u) << (int)Esp32c6SpiLayout.CLOCK_CLKCNT_L_LSB);
            }
        }
        _actualHz = (int)(module / divisor);
        _polls = 1000 + BufferBytes * 8 * (int)divisor / 2;
        return register;
    }

    /// <summary>Clocks <paramref name="count"/> bytes out of <paramref name="writeBuffer"/> (empty = zeros) while
    /// as many arrive in <paramref name="readBuffer"/> (empty = discarded). Answers 0 when every byte went out and
    /// came back, and <c>3</c> (the seam's other-error status) when the controller did not finish; it is then
    /// held in reset until <see cref="Configure"/>, which the next <see cref="System.Device.Spi.SpiDevice"/>
    /// transfer calls.</summary>
    public override int TransferFullDuplex(System.ReadOnlySpan<byte> writeBuffer, System.Span<byte> readBuffer, int count)
    {
        int done = 0;
        while (done < count)
        {
            int part = count - done;
            if (part > BufferBytes) part = BufferBytes;
            for (int at = 0; at < part; at += 4)
            {
                uint word = 0u;
                for (int lane = 0; lane < 4 && at + lane < part && !writeBuffer.IsEmpty; lane++)
                {
                    word |= (uint)writeBuffer[done + at + lane] << (8 * lane);
                }
                Mmio.Write32(_buffer + (uint)at, word);
            }
            if (!Run(part))
            {
                Mmio.Write32(_binding.PcrConf, Esp32c6PcrLayout.SPI2_CONF_CLK_EN | Esp32c6PcrLayout.SPI2_CONF_RST_EN);
                _up = false;
                ConfiguredFor = null;
                return OtherError;
            }
            for (int at = 0; at < part && !readBuffer.IsEmpty; at += 4)
            {
                uint word = Mmio.Read32(_buffer + (uint)at);
                for (int lane = 0; lane < 4 && at + lane < part; lane++)
                {
                    readBuffer[done + at + lane] = (byte)(word >> (8 * lane));
                }
            }
            done += part;
        }
        return Ok;
    }

    bool Run(int count)
    {
        Mmio.Write32(_length, (uint)(count * 8 - 1));
        Mmio.Write32(_dmaConf, Esp32c6SpiLayout.DMA_CONF_RX_AFIFO_RST | Esp32c6SpiLayout.DMA_CONF_BUF_AFIFO_RST
            | Esp32c6SpiLayout.DMA_CONF_DMA_AFIFO_RST);
        Mmio.Write32(_intClr, Esp32c6SpiLayout.DMA_INT_CLR_TRANS_DONE);
        if (!Update()) return false;
        Mmio.Write32(_cmd, Esp32c6SpiLayout.CMD_USR);
        for (int poll = 0; poll < _polls; poll++)
        {
            if ((Mmio.Read32(_intRaw) & Esp32c6SpiLayout.DMA_INT_RAW_TRANS_DONE) != 0u) return true;
        }
        return false;
    }

    bool Update()
    {
        Mmio.Write32(_cmd, Esp32c6SpiLayout.CMD_UPDATE);
        for (int poll = 0; poll < _polls; poll++)
        {
            if ((Mmio.Read32(_cmd) & Esp32c6SpiLayout.CMD_UPDATE) == 0u) return true;
        }
        return false;
    }

    /// <summary>Drives the managed chip-select line; a no-op when the settings name no chip select. Every
    /// transfer has ended by the time it returns, so a release never cuts one off.</summary>
    public override void SetChipSelect(bool asserted)
    {
        if (_select < 0) return;
        bool high = asserted == _selectActiveHigh;
        Mmio.Write32(Esp32c6Instances.GPIO_BASE + (high ? Esp32c6GpioLayout.OUT_W1TS_OFF : Esp32c6GpioLayout.OUT_W1TC_OFF),
            1u << _select);
    }

    /// <summary>The number of chip selects the binding names for this bus.</summary>
    public override int ChipSelectCount { get { return _binding.ChipSelectPins.Length; } }

    /// <summary>The GPIO chip-select line <paramref name="line"/> drives: the binding's table
    /// entry.</summary>
    public override int GetChipSelectPin(int line) { return _binding.ChipSelectPins[line]; }

    /// <summary>The realized bit rate: at or below the request, unless the request is below the slowest
    /// clock.</summary>
    public override int ActualClockFrequency { get { return _actualHz; } }
}
