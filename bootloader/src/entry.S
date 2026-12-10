    .section .text.boot
    .global _start
_start:
    /* ARM64 Image header (64 bytes): branch over it, magic at offset 56. */
    b       1f
    .word   0
    .quad   0              /* text_offset */
    .quad   0              /* image_size (filled by the packer if needed) */
    .quad   0              /* flags */
    .quad   0
    .quad   0
    .quad   0
    .word   0x644d5241     /* "ARM\x64" */
    .word   0
1:
    ldr     x1, =__stack_top
    mov     sp, x1
    mov     x19, x0        /* keep the DTB pointer */
    bl      silverboot_entry
2:  wfe
    b       2b
