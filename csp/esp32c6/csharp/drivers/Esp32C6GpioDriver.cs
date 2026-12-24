// A System.Device.Gpio driver for the GPIO lines of an ESP32-C6, over Lamella.Hardware.Mmio.
using System.Device.Gpio;
using Lamella.Hardware;

/// <summary>Drives the GPIO lines of an ESP32-C6, which a program numbers as the chip does: GPIO0 is
/// pin 0.</summary>
internal sealed class Esp32C6GpioDriver : GpioDriver
{
    const uint GPIO_OUT_W1TS = 0x60091008;
    const uint GPIO_OUT_W1TC = 0x6009100C;
    const uint GPIO_ENABLE = 0x60091020;
    const uint GPIO_ENABLE_W1TS = 0x60091024;
    const uint GPIO_ENABLE_W1TC = 0x60091028;
    const uint GPIO_IN = 0x6009103C;

    const uint GPIO_FUNC0_OUT_SEL_CFG = 0x60091554;
    const uint SIG_GPIO_OUT = 128;

    const uint IO_MUX_GPIO0 = 0x60090004;
    const uint FUN_WPD = 0x80;
    const uint FUN_WPU = 0x100;
    const uint FUN_IE = 0x200;
    const uint FUN_DRV_DEFAULT = 0x800;
    const uint MCU_SEL_GPIO = 0x1000;

    const uint GPIO_PIN0 = 0x60091074;
    const uint PAD_DRIVER = 0x4;

    const int Lines = 31;

    readonly uint _bonded;
    readonly uint _kept;

    /// <summary>A driver over the pads <paramref name="bonded"/> marks, those the part's package brings
    /// out, a bit each with GPIO0 in bit 0. <paramref name="kept"/> marks the pads among them that the
    /// board keeps, so that no program reconfigures them.</summary>
    /// <exception cref="System.ArgumentException"><paramref name="kept"/> marks a pad that the package
    /// does not bond.</exception>
    internal Esp32C6GpioDriver(uint bonded, uint kept)
    {
        if ((kept & ~bonded) != 0u)
        {
            throw new System.ArgumentException("the board keeps a pad that the part's package does not bond");
        }
        _bonded = bonded;
        _kept = kept;
    }

    protected internal override int PinCount { get { return Lines; } }

    /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="pinNumber"/> names no pad of
    /// this part's package.</exception>
    protected internal override void OpenPin(int pinNumber)
    {
        CheckPad(pinNumber);
    }

    protected internal override void ClosePin(int pinNumber)
    {
        if (!IsPad(pinNumber) || IsKept(pinNumber)) return;

        Mmio.Write32(GPIO_ENABLE_W1TC, 1u << pinNumber);
        Mmio.Write32(GPIO_FUNC0_OUT_SEL_CFG + (uint)(pinNumber * 4), SIG_GPIO_OUT);
        Mmio.Write32(IO_MUX_GPIO0 + (uint)(pinNumber * 4), MCU_SEL_GPIO | FUN_DRV_DEFAULT | FUN_IE);
    }

    /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="pinNumber"/> names no pad of
    /// this part's package.</exception>
    /// <exception cref="System.ArgumentException">The board keeps the pin.</exception>
    protected internal override void SetPinMode(int pinNumber, PinMode mode)
    {
        CheckPad(pinNumber);
        if (IsKept(pinNumber))
        {
            throw new System.ArgumentException("GPIO" + pinNumber.ToString() + " is reserved by the board");
        }
        uint mux = MCU_SEL_GPIO | FUN_DRV_DEFAULT | FUN_IE;
        uint mask = 1u << pinNumber;
        uint route = GPIO_FUNC0_OUT_SEL_CFG + (uint)(pinNumber * 4);
        if (mode == PinMode.Output)
        {
            uint pad = GPIO_PIN0 + (uint)(pinNumber * 4);
            Mmio.Write32(route, SIG_GPIO_OUT);
            Mmio.Write32(pad, Mmio.Read32(pad) & ~PAD_DRIVER);
            Mmio.Write32(IO_MUX_GPIO0 + (uint)(pinNumber * 4), mux);
            Mmio.Write32(GPIO_ENABLE_W1TS, mask);
        }
        else
        {
            if (mode == PinMode.InputPullUp) mux |= FUN_WPU;
            else if (mode == PinMode.InputPullDown) mux |= FUN_WPD;
            Mmio.Write32(IO_MUX_GPIO0 + (uint)(pinNumber * 4), mux);
            Mmio.Write32(GPIO_ENABLE_W1TC, mask);
            Mmio.Write32(route, SIG_GPIO_OUT);
        }
    }

    protected internal override void SetPinMode(int pinNumber, PinMode mode, PinValue initialValue)
    {
        if (mode == PinMode.Output && IsPinModeSupported(pinNumber, mode)) Write(pinNumber, initialValue);
        SetPinMode(pinNumber, mode);
    }

    /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="pinNumber"/> names no pad of
    /// this part's package.</exception>
    protected internal override PinMode GetPinMode(int pinNumber)
    {
        CheckPad(pinNumber);
        if (((Mmio.Read32(GPIO_ENABLE) >> pinNumber) & 1u) != 0u) return PinMode.Output;
        uint mux = Mmio.Read32(IO_MUX_GPIO0 + (uint)(pinNumber * 4));
        if ((mux & FUN_WPU) != 0u) return PinMode.InputPullUp;
        if ((mux & FUN_WPD) != 0u) return PinMode.InputPullDown;
        return PinMode.Input;
    }

    /// <summary>Whether a program can set the pin to <paramref name="mode"/>: each of the four modes, on a
    /// pad the part's package bonds and the board does not keep.</summary>
    protected internal override bool IsPinModeSupported(int pinNumber, PinMode mode)
    {
        bool known = mode == PinMode.Input || mode == PinMode.Output
            || mode == PinMode.InputPullUp || mode == PinMode.InputPullDown;
        return known && IsPad(pinNumber) && !IsKept(pinNumber);
    }

    /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="pinNumber"/> names no pad of
    /// this part's package.</exception>
    protected internal override PinValue Read(int pinNumber)
    {
        CheckPad(pinNumber);
        return (int)((Mmio.Read32(GPIO_IN) >> pinNumber) & 1u);
    }

    /// <exception cref="System.ArgumentOutOfRangeException"><paramref name="pinNumber"/> names no pad of
    /// this part's package.</exception>
    protected internal override void Write(int pinNumber, PinValue value)
    {
        CheckPad(pinNumber);
        if ((bool)value) Mmio.Write32(GPIO_OUT_W1TS, 1u << pinNumber);
        else Mmio.Write32(GPIO_OUT_W1TC, 1u << pinNumber);
    }


    /// <summary>Not supported: this driver does not implement pin-change events.</summary>
    protected internal override void AddCallbackForPinValueChangedEvent(
        int pinNumber, PinEventTypes eventTypes, PinChangeEventHandler callback)
    {
        throw new System.NotSupportedException("ESP32-C6 pin-change events are not implemented");
    }

    /// <summary>Not supported: this driver does not implement pin-change events.</summary>
    protected internal override void RemoveCallbackForPinValueChangedEvent(int pinNumber, PinChangeEventHandler callback)
    {
        throw new System.NotSupportedException("ESP32-C6 pin-change events are not implemented");
    }

    bool IsPad(int pinNumber)
    {
        return (uint)pinNumber < (uint)Lines && ((_bonded >> pinNumber) & 1u) != 0u;
    }

    bool IsKept(int pinNumber)
    {
        return ((_kept >> pinNumber) & 1u) != 0u;
    }

    void CheckPad(int pinNumber)
    {
        if (IsPad(pinNumber)) return;
        if ((uint)pinNumber >= (uint)Lines)
        {
            throw new System.ArgumentOutOfRangeException("pinNumber", "The ESP32-C6 numbers its pins 0 to "
                + (Lines - 1).ToString() + ".");
        }
        throw new System.ArgumentOutOfRangeException("pinNumber", "GPIO" + pinNumber.ToString()
            + " is not a pad of this part's package.");
    }
}
