/* silverboot: Linux arm64 Image layout, loaded by ABL/QEMU/UEFI.
 * The container is appended after the image by tools/mkcontainer.py. */
ENTRY(_start)

SECTIONS
{
    . = 0x0;
    .text : { *(.text.boot) *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.*) }
    .bss : { *(.bss .bss.*) *(COMMON) }

    . = ALIGN(16);
    __image_end = .;

    . = ALIGN(4096);
    .stack (NOLOAD) : {
        __stack_bottom = .;
        . += 0x10000;
        __stack_top = .;
    }
}
