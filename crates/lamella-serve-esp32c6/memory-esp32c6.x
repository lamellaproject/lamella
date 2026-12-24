/* ESP32-C6 (RISC-V RV32IMAC HP core) -- an image the chip boots DIRECTLY from its SPI flash, with
   no bootloader (ESP32-C6 Technical Reference Manual, version 1.2, section 9.2.2, "Direct Boot").

   - The image is the flash from offset 0. Its first two words are 0xAEDB041D, which select direct
     boot; the tool that lays the image out writes them, so this program starts after them.
   - The ROM maps the flash linearly at 0x42000000 -- address 0x42000000 + x reads flash offset x --
     and jumps to 0x42000008, the first instruction after the two words. So code (.text) and
     constants (.rodata) execute and are read in place, at their flash offsets.
   - Nothing is loaded into RAM. .data's initial values are stored in flash after .rodata; _start
     copies them to RAM and zeroes .bss before any Rust code reads a static.

   Every byte the program holds therefore has its load address in FLASH, and goes at flash offset
   (its load address - 0x42000000). .data's run address is in RAM, and .bss has no bytes in the
   image at all.

   RAM is the bottom 0x6E610 bytes of the 512 KB HP SRAM, which starts at 0x40800000 (Table 5.3-1);
   the stack is at its top, growing down. The ROM's own stack and data sit above it, and the image
   never calls into the ROM.

   The first 4 MiB of the flash, the size of the ESP32-C6FH4's in-package flash (the chip's
   datasheet, Table 1-1), are shared out here. The image takes the first 3 MiB: FLASH ends there, so
   an image that outgrows it fails to link. The fourth is STORE, the deploy store's window: the
   firmware writes a deployed program there itself (src/esp32c6_store.rs), and a boot runs the
   program it finds there. Nothing is linked into it, and the firmware finds it by the two symbols
   below. */
MEMORY
{
  FLASH (rx) : ORIGIN = 0x42000008, LENGTH = 3M - 8
  STORE (r)  : ORIGIN = 0x42300000, LENGTH = 1M
  RAM (rwx)  : ORIGIN = 0x40800000, LENGTH = 0x6E610
}

/* The deploy store's window: its first byte, and the byte after its last. */
_store_window_start = ORIGIN(STORE);
_store_window_end = ORIGIN(STORE) + LENGTH(STORE);

ENTRY(_start)

SECTIONS
{
  /* The ROM jumps here, to the first instruction after the two words. An output section of its
     own, so the trap vector's alignment below cannot move it. */
  .entry :
  {
    KEEP(*(.text.start))
  } > FLASH

  /* The trap vector table, on its 256-byte boundary. */
  .vectors : ALIGN(256)
  {
    KEEP(*(.text.vectors))
  } > FLASH

  .text : ALIGN(4)
  {
    *(.text .text.*)
  } > FLASH

  .rodata : ALIGN(4)
  {
    *(.rodata .rodata.*)
    *(.srodata .srodata.*)
    . = ALIGN(4);
  } > FLASH

  /* Runs in RAM, stored in flash after .rodata; _start copies it. __global_pointer$ sits 0x800 into
     the small data, so a gp-relative access (+/- 2 KB) reaches all of .sdata and .sbss. */
  .data : ALIGN(4)
  {
    _sdata = .;
    PROVIDE(__global_pointer$ = . + 0x800);
    *(.sdata .sdata.* .sdata2 .sdata2.*)
    *(.data .data.*)
    . = ALIGN(4);
    _edata = .;
  } > RAM AT > FLASH

  _sidata = LOADADDR(.data);

  .bss (NOLOAD) : ALIGN(4)
  {
    _sbss = .;
    *(.sbss .sbss.*)
    *(.bss .bss.*)
    *(COMMON)
    . = ALIGN(4);
    _ebss = .;
  } > RAM

  .noinit (NOLOAD) : ALIGN(4)
  {
    *(.noinit .noinit.*)
    *(.uninit .uninit.*)
  } > RAM

  _stack_top = ORIGIN(RAM) + LENGTH(RAM);

  /DISCARD/ : { *(.eh_frame .eh_frame_hdr) *(.riscv.attributes) *(.comment) }
}

/* The direct-boot contract, checked when the image links rather than when a board fails to boot. */
ASSERT(_start == 0x42000008, "direct boot enters at 0x42000008: _start must be the first instruction after the two words that select it")
ASSERT(_vector_table % 256 == 0, "the ESP32-C6's mtvec takes only a base aligned to 256 bytes")
ASSERT(_trap - _vector_table == 32 * 4, "the trap vector table is 32 entries of 4 bytes, one per interrupt")
ASSERT(_sidata >= ORIGIN(FLASH) && _sidata + (_edata - _sdata) <= ORIGIN(FLASH) + LENGTH(FLASH), ".data's initial values must be stored in flash")
ASSERT(ORIGIN(FLASH) + LENGTH(FLASH) <= ORIGIN(STORE), "the image must end before the deploy store's window, or a deploy would erase the firmware")
ASSERT(ORIGIN(STORE) % 4096 == 0 && LENGTH(STORE) % 4096 == 0, "the deploy store's window is whole 4 KiB sectors, the unit the flash erases")
