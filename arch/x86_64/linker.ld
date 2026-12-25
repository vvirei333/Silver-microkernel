/* Silver x86_64 early boot image, loaded by QEMU `-kernel` (Multiboot 1)
 * at 1 MiB. The boot stub identity-maps the first 1 GiB with 2 MiB pages
 * and jumps to long mode; the Rust `kmain` then runs at the same physical
 * addresses (no higher-half switch in this stage). */
ENTRY(_start)

SECTIONS
{
    . = 1M;

    .text.boot : {
        KEEP(*(.text.boot))
    }

    .text : {
        *(.text .text.*)
    }

    .rodata : {
        *(.rodata .rodata.*)
    }

    .limine_requests : ALIGN(8) {
        KEEP(*(.limine_requests_start))
        KEEP(*(.limine_requests))
        KEEP(*(.limine_requests_end))
    }

    .data : {
        *(.data .data.*)
    }

    .bss : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }
}
