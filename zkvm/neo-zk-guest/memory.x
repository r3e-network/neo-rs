/* Bare-metal RV32IM zkVM guest memory layout (SP1-aligned address space). */
MEMORY
{
    INPUT  (r)   : ORIGIN = 0x00200000, LENGTH = 8M
    OUTPUT (rw)  : ORIGIN = 0x00A00000, LENGTH = 64K
    RAM    (rwx) : ORIGIN = 0x00A10000, LENGTH = 57280K
}

ENTRY(_start)

PROVIDE(_input_start  = ORIGIN(INPUT));
PROVIDE(_input_len    = LENGTH(INPUT));
PROVIDE(_output_start = ORIGIN(OUTPUT));
PROVIDE(_output_len   = LENGTH(OUTPUT));

SECTIONS
{
    .text : ALIGN(4)
    {
        *(.text._start)
        *(.text .text.*)
    } > RAM

    .rodata : ALIGN(4)
    {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    } > RAM

    .data : ALIGN(4)
    {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } > RAM

    .bss (NOLOAD) : ALIGN(4)
    {
        __bss_start = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        . = ALIGN(4);
        __bss_end = .;
    } > RAM

    _stack_top = ORIGIN(RAM) + LENGTH(RAM);

    ASSERT(ADDR(.text) >= ORIGIN(OUTPUT) + LENGTH(OUTPUT), ".text overlaps OUTPUT window")
    ASSERT(__bss_end + 1024K <= _stack_top, "Insufficient stack headroom above BSS")

    /DISCARD/ :
    {
        *(.eh_frame*)
        *(.comment*)
    }
}
