// A Lamella.Hardware.I2cDriver for the ESP32-C6's I2C controller, as the bus's master, over Lamella.Hardware.Mmio.
using System;
using System.Device.I2c;
using Lamella.Boards;
using Lamella.Generated;
using Lamella.Hardware;

internal sealed class Esp32C6I2cDriver : I2cDriver
{
    readonly uint _ctr;
    readonly uint _sr;
    readonly uint _fifoConf;
    readonly uint _data;
    readonly uint _intRaw;
    readonly uint _intClr;
    readonly uint _commands;
    readonly uint _timerOp;
    readonly uint _timerLow;
    readonly Esp32C6I2cBinding _binding;
    uint _waitTicks;

    const uint ClockLowLimitUs = 25000;
    const uint ListBitTimes = 300;
    const int ClearPulses = 9;
    const uint ClearHalfUs = 5;
    const uint ClearLimitUs = 5000;

    const int StillLooks = 16;
    const uint ClockHighLimitUs = 50;
    const int Nobody = 0;
    const int ADevice = 1;
    const int AController = 2;
    const int Unknown = 3;
    const int TimerReadings = 1000;
    const int TimerPolls = 100;
    const uint LongestLimit = 23;

    /// <summary>Binds the driver to one controller and its two pins; no hardware is touched until
    /// <see cref="Configure"/>.</summary>
    internal Esp32C6I2cDriver(Esp32C6I2cBinding binding)
    {
        _binding = binding;
        uint i2c = binding.I2cBase;
        _ctr = i2c + Esp32c6I2cLayout.CTR_OFF;
        _sr = i2c + Esp32c6I2cLayout.SR_OFF;
        _fifoConf = i2c + Esp32c6I2cLayout.FIFO_CONF_OFF;
        _data = i2c + Esp32c6I2cLayout.DATA_OFF;
        _intRaw = i2c + Esp32c6I2cLayout.INT_RAW_OFF;
        _intClr = i2c + Esp32c6I2cLayout.INT_CLR_OFF;
        _commands = i2c + Esp32c6I2cLayout.COMD0_OFF;
        _timerOp = Esp32c6Instances.SYSTIMER_BASE + Esp32c6SystimerLayout.UNIT0_OP_OFF;
        _timerLow = Esp32c6Instances.SYSTIMER_BASE + Esp32c6SystimerLayout.UNIT0_VALUE_LO_OFF;
    }

    /// <summary>The rates the controller runs its bus at: 100000 (standard mode) and 400000 (fast
    /// mode).</summary>
    public override int[] Rates
    {
        get
        {
            int[] rates = new int[2];
            rates[0] = 100000;
            rates[1] = 400000;
            return rates;
        }
    }

    /// <summary>Brings the controller up as the bus's master at <paramref name="busHz"/>, 100000
    /// (standard mode) or 400000 (fast mode), on its two pins as open-drain lines with the pads' own
    /// pull-ups on, and frees a data line that a device was left holding low. Those pull-ups are too weak
    /// for fast mode, which needs resistors on the bus.</summary>
    /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="busHz"/> is neither
    /// rate.</exception>
    /// <exception cref="System.InvalidOperationException">The system timer, which times every wait on the
    /// bus, is not counting.</exception>
    public override void Configure(int busHz)
    {
        if (!Serves(busHz))
        {
            throw new ArgumentOutOfRangeException("busHz", "the ESP32-C6's I2C runs at 100000 or 400000 Hz");
        }
        RequireTimer();
        _waitTicks = (ClockLowLimitUs + (ListBitTimes * 1000000u + (uint)busHz - 1u) / (uint)busHz)
            * Esp32c6SystimerLayout.TICKS_PER_US;
        _fast = busHz == 400000;
        Route(_binding.Sda, Esp32c6GpioLayout.SIG_I2CEXT0_SDA);
        Route(_binding.Scl, Esp32c6GpioLayout.SIG_I2CEXT0_SCL);
        Restart(true);
    }

    bool _fast;
    bool _othersBus;

    static void Route(uint pin, uint signal)
    {
        uint matrix = Esp32c6Instances.GPIO_BASE;
        uint pad = matrix + Esp32c6GpioLayout.PIN0_OFF + pin * Esp32c6GpioLayout.STRIDE;
        Mmio.Write32(pad, Mmio.Read32(pad) | Esp32c6GpioLayout.PIN0_PAD_DRIVER);
        Join(pin, signal);
        Mmio.Write32(matrix + Esp32c6GpioLayout.FUNC0_IN_SEL_CFG_OFF + signal * Esp32c6GpioLayout.STRIDE,
            pin | Esp32c6GpioLayout.FUNC0_IN_SEL_CFG_SEL);
        Mmio.Write32(Esp32c6Instances.IO_MUX_BASE + Esp32c6IoMuxLayout.GPIO0_OFF + pin * Esp32c6IoMuxLayout.GPIO_STRIDE,
            (1u << (int)Esp32c6IoMuxLayout.GPIO0_MCU_SEL_LSB)
                | (Esp32c6IoMuxLayout.FUN_DRV_DEFAULT << (int)Esp32c6IoMuxLayout.GPIO0_FUN_DRV_LSB)
                | Esp32c6IoMuxLayout.GPIO0_FUN_IE | Esp32c6IoMuxLayout.GPIO0_FUN_WPU);
    }

    static void Join(uint pin, uint signal)
    {
        Mmio.Write32(Esp32c6Instances.GPIO_BASE + Esp32c6GpioLayout.FUNC0_OUT_SEL_CFG_OFF + pin * Esp32c6GpioLayout.STRIDE,
            signal);
    }

    void Restart(bool clear)
    {
        Mmio.Write32(_binding.PcrSclkConf, Esp32c6PcrLayout.I2C_SCLK_CONF_SCLK_EN
            | (Esp32c6PcrLayout.I2C_SCLK_SEL_XTAL << (int)Esp32c6PcrLayout.I2C_SCLK_CONF_SCLK_SEL_LSB));
        Mmio.Write32(_binding.PcrConf, Esp32c6PcrLayout.I2C_CONF_CLK_EN | Esp32c6PcrLayout.I2C_CONF_RST_EN);
        Mmio.Write32(_binding.PcrConf, Esp32c6PcrLayout.I2C_CONF_CLK_EN);
        if (clear) ClearBus();
        else _othersBus = true;
        Program();
    }

    void Program()
    {
        uint i2c = _binding.I2cBase;
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_LOW_PERIOD_OFF, _fast ? 54u : 190u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_HIGH_PERIOD_OFF,
            ((_fast ? 11u : 39u) << (int)Esp32c6I2cLayout.SCL_HIGH_PERIOD_SCL_WAIT_HIGH_PERIOD_LSB) | (_fast ? 25u : 161u));
        Mmio.Write32(i2c + Esp32c6I2cLayout.SDA_HOLD_OFF, 12u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SDA_SAMPLE_OFF, _fast ? 18u : 100u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_START_HOLD_OFF, _fast ? 25u : 161u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_RSTART_SETUP_OFF, _fast ? 25u : 190u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_STOP_SETUP_OFF, _fast ? 25u : 161u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_STOP_HOLD_OFF, _fast ? 54u : 190u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.FILTER_CFG_OFF,
            Esp32c6I2cLayout.FILTER_CFG_SCL_FILTER_EN | Esp32c6I2cLayout.FILTER_CFG_SDA_FILTER_EN
                | (7u << (int)Esp32c6I2cLayout.FILTER_CFG_SCL_FILTER_THRES_LSB)
                | (7u << (int)Esp32c6I2cLayout.FILTER_CFG_SDA_FILTER_THRES_LSB));
        Mmio.Write32(i2c + Esp32c6I2cLayout.TO_OFF, 0u);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_ST_TIME_OUT_OFF, LongestLimit);
        Mmio.Write32(i2c + Esp32c6I2cLayout.SCL_MAIN_ST_TIME_OUT_OFF, LongestLimit);
        Mmio.Write32(_ctr, Master);
        Mmio.Write32(_ctr, Master | Esp32c6I2cLayout.CTR_CONF_UPGATE);
    }

    const uint Master = Esp32c6I2cLayout.CTR_MS_MODE | Esp32c6I2cLayout.CTR_SDA_FORCE_OUT
        | Esp32c6I2cLayout.CTR_SCL_FORCE_OUT | Esp32c6I2cLayout.CTR_ARBITRATION_EN;

    void ClearBus()
    {
        uint start = Now();
        int who = Watch(start);
        if (who != Unknown) _othersBus = who == AController;
        if (who != ADevice) return;
        uint sda = 1u << (int)_binding.Sda;
        uint scl = 1u << (int)_binding.Scl;
        uint matrix = Esp32c6Instances.GPIO_BASE;
        uint release = matrix + Esp32c6GpioLayout.OUT_W1TS_OFF;
        uint pull = matrix + Esp32c6GpioLayout.OUT_W1TC_OFF;
        Mmio.Write32(release, sda | scl);
        Mmio.Write32(matrix + Esp32c6GpioLayout.ENABLE_W1TS_OFF, sda | scl);
        Join(_binding.Sda, Esp32c6GpioLayout.SIG_GPIO_OUT);
        Join(_binding.Scl, Esp32c6GpioLayout.SIG_GPIO_OUT);
        bool clocking = AwaitClock(start);
        for (int pulse = 0; clocking && pulse < ClearPulses && !IsHigh(_binding.Sda); pulse++)
        {
            Pause();
            Mmio.Write32(pull, scl);
            Pause();
            Mmio.Write32(pull, sda);
            Pause();
            Mmio.Write32(release, scl);
            clocking = AwaitClock(start);
            Pause();
            Mmio.Write32(release, sda);
            Pause();
        }
        Join(_binding.Sda, Esp32c6GpioLayout.SIG_I2CEXT0_SDA);
        Join(_binding.Scl, Esp32c6GpioLayout.SIG_I2CEXT0_SCL);
        Mmio.Write32(matrix + Esp32c6GpioLayout.ENABLE_W1TC_OFF, sda | scl);
    }

    int Watch(uint start)
    {
        bool sda = IsHigh(_binding.Sda);
        bool scl = IsHigh(_binding.Scl);
        bool moved = false;
        int still = 0;
        uint since = start;
        while (true)
        {
            uint now = Now();
            if (still == 0) since = now;
            bool sdaNow = IsHigh(_binding.Sda);
            bool sclNow = IsHigh(_binding.Scl);
            if (sdaNow != sda || sclNow != scl)
            {
                sda = sdaNow;
                scl = sclNow;
                moved = true;
                still = 0;
            }
            else if (scl)
            {
                still++;
                if (still >= StillLooks && now - since > ClockHighLimitUs * Esp32c6SystimerLayout.TICKS_PER_US)
                {
                    return sda ? Nobody : ADevice;
                }
            }
            if (now - start > ClearLimitUs * Esp32c6SystimerLayout.TICKS_PER_US) return moved ? AController : Unknown;
        }
    }

    bool AwaitClock(uint start)
    {
        while (!IsHigh(_binding.Scl))
        {
            if (Now() - start > ClearLimitUs * Esp32c6SystimerLayout.TICKS_PER_US) return IsHigh(_binding.Scl);
        }
        return true;
    }

    void Pause()
    {
        uint start = Now();
        while (Now() - start < ClearHalfUs * Esp32c6SystimerLayout.TICKS_PER_US)
        {
        }
    }

    static bool IsHigh(uint pin)
    {
        return ((Mmio.Read32(Esp32c6Instances.GPIO_BASE + Esp32c6GpioLayout.IN_OFF) >> (int)pin) & 1u) != 0u;
    }

    /// <summary>START, the address, <paramref name="count"/> bytes, STOP. With no bytes it is the address
    /// alone. A wait that runs out abandons the transfer and answers
    /// <see cref="I2cDriver.TimedOut"/>.</summary>
    public override int Write(int address, System.ReadOnlySpan<byte> buffer, int count)
    {
        if (address < 0 || address > 0x7F || count < 0) return InvalidRequest;
        int status = Address(address, false, count == 0);
        if (status != Ok || count == 0) return status;
        return WriteBytes(buffer, count, true);
    }

    /// <summary>START, the address, <paramref name="count"/> bytes read, STOP. A read of no bytes, whose STOP
    /// the device would keep from being made, answers <see cref="I2cDriver.InvalidRequest"/>.</summary>
    public override int Read(int address, System.Span<byte> buffer, int count)
    {
        if (address < 0 || address > 0x7F || count < 1) return InvalidRequest;
        int status = Address(address, true, false);
        return status != Ok ? status : ReadBytes(buffer, count);
    }

    /// <summary>START, the address, the bytes to write, a repeated START, the address, the bytes read,
    /// STOP. A read half of no bytes answers <see cref="I2cDriver.InvalidRequest"/>.</summary>
    public override int WriteRead(int address, System.ReadOnlySpan<byte> writeBuffer, int writeCount,
                                  System.Span<byte> readBuffer, int readCount)
    {
        if (address < 0 || address > 0x7F || writeCount < 0 || readCount < 1) return InvalidRequest;
        int status = Address(address, false, false);
        if (status == Ok && writeCount > 0) status = WriteBytes(writeBuffer, writeCount, false);
        if (status == Ok) status = Again(address);
        return status != Ok ? status : ReadBytes(readBuffer, readCount);
    }

    int Address(int address, bool read, bool last)
    {
        if (_othersBus || !IsHigh(_binding.Sda))
        {
            Restart(true);
            if (_othersBus || !IsHigh(_binding.Sda)) return TimedOut;
        }
        ClearMemories();
        return SendAddress(address, read, last, false);
    }

    int Again(int address)
    {
        return SendAddress(address, true, false, true);
    }

    int SendAddress(int address, bool read, bool last, bool goesOn)
    {
        Mmio.Write32(_data, ((uint)address << 1) | (read ? 1u : 0u));
        Command(0, Esp32c6I2cLayout.OP_RSTART, 0u);
        Command(1, Esp32c6I2cLayout.OP_WRITE, 1u | Esp32c6I2cLayout.COMD0_ACK_CHECK_EN);
        Command(2, last ? Esp32c6I2cLayout.OP_STOP : Esp32c6I2cLayout.OP_END, 0u);
        return Run(AddressNack, goesOn);
    }

    int WriteBytes(System.ReadOnlySpan<byte> buffer, int count, bool stop)
    {
        int sent = 0;
        while (sent < count)
        {
            int part = count - sent;
            if (part > (int)Esp32c6I2cLayout.FIFO_DEPTH) part = (int)Esp32c6I2cLayout.FIFO_DEPTH;
            for (int index = 0; index < part; index++) Mmio.Write32(_data, buffer[sent + index]);
            sent += part;
            Command(0, Esp32c6I2cLayout.OP_WRITE, (uint)part | Esp32c6I2cLayout.COMD0_ACK_CHECK_EN);
            Command(1, stop && sent == count ? Esp32c6I2cLayout.OP_STOP : Esp32c6I2cLayout.OP_END, 0u);
            int status = Run(DataNack, true);
            if (status != Ok) return status;
        }
        return Ok;
    }

    int ReadBytes(System.Span<byte> buffer, int count)
    {
        int taken = 0;
        while (taken < count)
        {
            int part = count - taken;
            if (part > (int)Esp32c6I2cLayout.FIFO_DEPTH) part = (int)Esp32c6I2cLayout.FIFO_DEPTH;
            bool last = taken + part == count;
            int slot = 0;
            uint acknowledged = (uint)(last ? part - 1 : part);
            if (acknowledged != 0u) Command(slot++, Esp32c6I2cLayout.OP_READ, acknowledged);
            if (last) Command(slot++, Esp32c6I2cLayout.OP_READ, 1u | Esp32c6I2cLayout.COMD0_ACK_VALUE);
            Command(slot, last ? Esp32c6I2cLayout.OP_STOP : Esp32c6I2cLayout.OP_END, 0u);
            int status = Run(DataNack, true);
            if (status != Ok) return status;
            for (int index = 0; index < part; index++) buffer[taken + index] = (byte)Mmio.Read32(_data);
            taken += part;
        }
        return Ok;
    }

    void Command(int slot, uint operation, uint rest)
    {
        Mmio.Write32(_commands + (uint)(slot * 4), (operation << (int)Esp32c6I2cLayout.COMD0_OP_CODE_LSB) | rest);
    }

    int Run(int nack, bool goesOn)
    {
        const uint ended = Esp32c6I2cLayout.INT_RAW_TRANS_COMPLETE | Esp32c6I2cLayout.INT_RAW_END_DETECT;
        const uint broken = Esp32c6I2cLayout.INT_RAW_ARBITRATION_LOST | Esp32c6I2cLayout.INT_RAW_TIME_OUT
            | Esp32c6I2cLayout.INT_RAW_SCL_ST_TO | Esp32c6I2cLayout.INT_RAW_SCL_MAIN_ST_TO;
        Mmio.Write32(_intClr, goesOn ? ended : Esp32c6I2cLayout.INT_CLR_ALL);
        if (goesOn)
        {
            uint before = Mmio.Read32(_intRaw);
            if ((before & broken) != 0u) return Broken(before);
        }
        Mmio.Write32(_ctr, Master | Esp32c6I2cLayout.CTR_TRANS_START);
        uint start = Now();
        while (true)
        {
            bool late = Now() - start > _waitTicks;
            uint raised = Mmio.Read32(_intRaw);
            if ((raised & broken) != 0u) return Broken(raised);
            if ((raised & Esp32c6I2cLayout.INT_RAW_NACK) != 0u) return Refused(nack);
            if ((raised & ended) != 0u) return Ok;
            if (late)
            {
                Restart(true);
                return TimedOut;
            }
        }
    }

    int Broken(uint raised)
    {
        bool lost = (raised & Esp32c6I2cLayout.INT_RAW_ARBITRATION_LOST) != 0u;
        Restart(!lost);
        return lost ? OtherError : TimedOut;
    }

    int Refused(int nack)
    {
        uint start = Now();
        while ((Mmio.Read32(_sr) & Esp32c6I2cLayout.SR_BUS_BUSY) != 0u)
        {
            if (Now() - start > _waitTicks)
            {
                Restart(true);
                return TimedOut;
            }
        }
        if ((Mmio.Read32(_intRaw) & Esp32c6I2cLayout.INT_RAW_ARBITRATION_LOST) != 0u) Restart(false);
        return nack;
    }

    void ClearMemories()
    {
        uint conf = Mmio.Read32(_fifoConf);
        uint resets = Esp32c6I2cLayout.FIFO_CONF_TX_FIFO_RST | Esp32c6I2cLayout.FIFO_CONF_RX_FIFO_RST;
        Mmio.Write32(_fifoConf, conf | resets);
        Mmio.Write32(_fifoConf, conf & ~resets);
    }

    uint Now()
    {
        Mmio.Write32(_timerOp, Esp32c6SystimerLayout.UNIT0_OP_UPDATE);
        for (int poll = 0; poll < TimerPolls; poll++)
        {
            if ((Mmio.Read32(_timerOp) & Esp32c6SystimerLayout.UNIT0_OP_VALUE_VALID) != 0u) break;
        }
        return Mmio.Read32(_timerLow);
    }

    void RequireTimer()
    {
        uint first = Now();
        for (int reading = 0; reading < TimerReadings; reading++)
        {
            if (Now() != first) return;
        }
        throw new InvalidOperationException(
            "the ESP32-C6's system timer is not counting, and every wait on the bus is timed by it");
    }
}
