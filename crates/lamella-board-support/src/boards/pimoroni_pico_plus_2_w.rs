//! The Pimoroni Pico Plus 2 W: an RP2350B with a 12 MHz crystal, a radio module and 8 MB of QSPI
//! PSRAM. Its console is UART0, transmitting on GP0, which a debug probe or any USB serial adapter
//! bridges to a host.

use crate::rp2350;

#[allow(dead_code)]
#[path = "../../../../bsp/boards/pimoroni-pico-plus-2-w/rust/pimoroni_pico_plus_2_w_bindings.rs"]
mod bindings;

/// The board as its generated bindings state it: the console on the `uart0` carrier at 115200 baud
/// under the default plan, that plan, and the PSRAM on the QSPI memory interface's second chip
/// select.
pub const BOARD: rp2350::Board = rp2350::Board {
    console: rp2350::Console {
        uart_base: bindings::UART0_BASE,
        release_mask: bindings::UART0_RESET_MASK,
        io_tx_ctrl: bindings::UART0_IO_TX_CTRL,
        pads_tx: bindings::UART0_PADS_TX,
        funcsel: bindings::UART0_FUNCSEL,
        ibrd: bindings::UART0_IBRD_115200_PLL_150_48,
        fbrd: bindings::UART0_FBRD_115200_PLL_150_48,
        clk_peri_hz: bindings::UART0_CLK_PERI_HZ,
    },
    plan: rp2350::Plan {
        xosc_hz: bindings::XOSC_HZ_PLL_150_48,
        pll_sys_fbdiv: bindings::PLL_SYS_FBDIV_PLL_150_48,
        pll_sys_prim: bindings::PLL_SYS_PRIM_PLL_150_48,
        pll_usb_fbdiv: bindings::PLL_USB_FBDIV_PLL_150_48,
        pll_usb_prim: bindings::PLL_USB_PRIM_PLL_150_48,
    },
    psram: Some(rp2350::Psram::from_facts(
        bindings::PSRAM_CS_PIN,
        bindings::MEMORY_PSRAM_PART,
        bindings::MEMORY_PSRAM_BASE,
        bindings::MEMORY_PSRAM_SIZE,
    )),
    psram_select: Some(bindings::PSRAM_CS_PIN as u8),
    radio_power: Some(bindings::RM2_WL_ON_PIN as u8),
}
.checked();

/// Where the board stores the network it joins.
pub const STORED_SETTINGS: rp2350::StoredSettings =
    rp2350::StoredSettings::at_the_end_of(bindings::MEMORY_FLASH_SIZE);
