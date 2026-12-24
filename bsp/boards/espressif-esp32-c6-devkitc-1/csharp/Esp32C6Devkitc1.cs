// Lamella.Boards.Espressif.Esp32C6Devkitc1 -- the Espressif ESP32-C6-DevKitC-1 (RISC-V RV32IMAC) board
using Lamella.Generated;
using Lamella.Hardware;

namespace Lamella.Boards.Espressif
{
    internal sealed class Esp32C6Devkitc1
    {
        /// <summary>The wire identity this board advertises (lamella_wire::product_model).</summary>
        public static readonly int BoardModel = EspressifEsp32C6Devkitc1Bindings.BOARD_MODEL;

        /// <summary>The UART TX/RX FIFO depth, single-sourced from the block layout.</summary>
        public static readonly int UartFifoDepth = (int)Esp32c6UartLayout.FIFO_DEPTH;

        /// <summary>UART0 on its native IO_MUX pins (TX GPIO16 / RX GPIO17 -- the ROM console,
        /// routed to the on-board USB-UART bridge), ready for <c>Init(baud)</c>.</summary>
        public Esp32C6Uart CreateUart()
        {
            return new Esp32C6Uart(new Esp32C6UartBinding(
                EspressifEsp32C6Devkitc1Bindings.UART0_BASE,
                EspressifEsp32C6Devkitc1Bindings.UART0_PCR_CONF,
                EspressifEsp32C6Devkitc1Bindings.UART0_PCR_SCLK_CONF,
                EspressifEsp32C6Devkitc1Bindings.UART0_IO_MUX_TX,
                EspressifEsp32C6Devkitc1Bindings.UART0_IO_MUX_RX,
                EspressifEsp32C6Devkitc1Bindings.UART0_MCU_SEL,
                EspressifEsp32C6Devkitc1Bindings.UART0_SCLK_HZ));
        }
    }
}
