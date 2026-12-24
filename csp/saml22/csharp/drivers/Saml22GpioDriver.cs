// A System.Device.Gpio driver for the Microchip SAML22, PA00..PA31 + PB00..PB31 + PC00..PC31.
using System.Device.Gpio;
using Lamella.Generated;
using Lamella.Hardware;

internal sealed class Saml22GpioDriver : GpioDriver
{
    protected internal override int PinCount { get { return 96; } }

    protected internal override void OpenPin(int pinNumber) { }

    protected internal override void ClosePin(int pinNumber)
    {
        Mmio.Write32(GroupBase(pinNumber) + Saml22PortLayout.DIRCLR_OFF, PinMask(pinNumber));
        Mmio.Write8(PinCfgAddress(pinNumber), 0);
    }

    protected internal override void SetPinMode(int pinNumber, PinMode mode)
    {
        uint group = GroupBase(pinNumber);
        uint mask = PinMask(pinNumber);
        if (mode == PinMode.Output)
        {
            Mmio.Write8(PinCfgAddress(pinNumber), (byte)Saml22PortLayout.PINCFG0_INEN);
            Mmio.Write32(group + Saml22PortLayout.DIRSET_OFF, mask);
            return;
        }

        Mmio.Write32(group + Saml22PortLayout.DIRCLR_OFF, mask);
        if (mode == PinMode.InputPullUp)
        {
            Mmio.Write32(group + Saml22PortLayout.OUTSET_OFF, mask);
            Mmio.Write8(PinCfgAddress(pinNumber),
                (byte)(Saml22PortLayout.PINCFG0_INEN | Saml22PortLayout.PINCFG0_PULLEN));
            return;
        }
        if (mode == PinMode.InputPullDown)
        {
            Mmio.Write32(group + Saml22PortLayout.OUTCLR_OFF, mask);
            Mmio.Write8(PinCfgAddress(pinNumber),
                (byte)(Saml22PortLayout.PINCFG0_INEN | Saml22PortLayout.PINCFG0_PULLEN));
            return;
        }
        Mmio.Write8(PinCfgAddress(pinNumber), (byte)Saml22PortLayout.PINCFG0_INEN);
    }

    protected internal override void SetPinMode(int pinNumber, PinMode mode, PinValue initialValue)
    {
        if (mode == PinMode.Output) Write(pinNumber, initialValue);
        SetPinMode(pinNumber, mode);
    }

    protected internal override PinMode GetPinMode(int pinNumber)
    {
        if ((Mmio.Read32(GroupBase(pinNumber) + Saml22PortLayout.DIR_OFF) & PinMask(pinNumber)) != 0u)
        {
            return PinMode.Output;
        }
        byte config = Mmio.Read8(PinCfgAddress(pinNumber));
        if ((config & (byte)Saml22PortLayout.PINCFG0_PULLEN) == 0)
        {
            return PinMode.Input;
        }
        uint level = Mmio.Read32(GroupBase(pinNumber) + Saml22PortLayout.OUT_OFF);
        return (level & PinMask(pinNumber)) != 0u ? PinMode.InputPullUp : PinMode.InputPullDown;
    }

    protected internal override bool IsPinModeSupported(int pinNumber, PinMode mode)
    {
        return mode == PinMode.Output || mode == PinMode.Input
            || mode == PinMode.InputPullUp || mode == PinMode.InputPullDown;
    }

    protected internal override PinValue Read(int pinNumber)
    {
        uint levels = Mmio.Read32(GroupBase(pinNumber) + Saml22PortLayout.IN_OFF);
        return (levels & PinMask(pinNumber)) != 0u ? PinValue.High : PinValue.Low;
    }

    protected internal override void Write(int pinNumber, PinValue value)
    {
        uint offset = (bool)value ? Saml22PortLayout.OUTSET_OFF : Saml22PortLayout.OUTCLR_OFF;
        Mmio.Write32(GroupBase(pinNumber) + offset, PinMask(pinNumber));
    }

    /// <summary>The logical pin number for a generated group base and pin index -- the form every
    /// board binding emits.</summary>
    /// <remarks>On the driver rather than on each board, because which group a BASE is happens to be
    /// family truth: the bases come from this family's instance map and the pins-per-group is this
    /// family's, so each board class carrying its own switch would be one copy per board of one
    /// fact. What stays a BOARD fact is which base a device sits on, and that is what a board passes
    /// in -- which is what lets one driver serve a board whose LED is on group A and one whose LED
    /// is on group C without either class knowing the difference.</remarks>
    /// <exception cref="System.ArgumentException">The base is not a PORT group of this family.</exception>
    public static int LogicalPin(uint groupBase, uint pin)
    {
        if (groupBase == Saml22Instances.PORTA_BASE) return (int)pin;
        if (groupBase == Saml22Instances.PORTB_BASE) return 32 + (int)pin;
        if (groupBase == Saml22Instances.PORTC_BASE) return 64 + (int)pin;
#if LAMELLA_CORLIB_LINKED
        throw new System.ArgumentException("not a PORT group base of this family");
#else
        throw new System.Exception("not a PORT group base of this family");
#endif
    }

    static uint GroupBase(int pinNumber)
    {
        if (pinNumber < 32) return Saml22Instances.PORTA_BASE;
        if (pinNumber < 64) return Saml22Instances.PORTB_BASE;
        return Saml22Instances.PORTC_BASE;
    }

    static uint PinMask(int pinNumber)
    {
        return 1u << (pinNumber & 31);
    }

    static uint PinCfgAddress(int pinNumber)
    {
        return GroupBase(pinNumber) + Saml22PortLayout.PINCFG0_OFF + (uint)(pinNumber & 31);
    }

    /// <summary>Not supported: this driver does not implement pin-change events.</summary>
    protected internal override void AddCallbackForPinValueChangedEvent(
        int pinNumber, PinEventTypes eventTypes, PinChangeEventHandler callback)
    {
#if LAMELLA_CORLIB_LINKED
        throw new System.NotSupportedException("SAML22 pin-change events are not implemented");
#else
        throw new System.Exception("SAML22 pin-change events are not implemented");
#endif
    }

    /// <summary>Not supported: this driver does not implement pin-change events.</summary>
    protected internal override void RemoveCallbackForPinValueChangedEvent(int pinNumber, PinChangeEventHandler callback)
    {
#if LAMELLA_CORLIB_LINKED
        throw new System.NotSupportedException("SAML22 pin-change events are not implemented");
#else
        throw new System.Exception("SAML22 pin-change events are not implemented");
#endif
    }
}
