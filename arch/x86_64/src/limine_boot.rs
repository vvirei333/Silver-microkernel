//! Long-mode-only entry and interrupt stubs for the Limine image.
//! The Multiboot 32-bit setup remains isolated in `boot.rs`.

core::arch::global_asm!(r#"
    .section .text.boot, "ax"
    .global limine_entry_stub
limine_entry_stub:
    cli
    lea boot_stack_top(%rip), %rsp
    xor %edi, %edi
    call kmain
1:  hlt
    jmp 1b

    .section .text, "ax"
    .global syscall_entry
syscall_entry:
    movq %rsp, user_rsp_slot(%rip)
    lea syscall_stack_top(%rip), %rsp
    pushq %rcx
    pushq %r11
    pushq %r10
    pushq %rdx
    pushq %rsi
    pushq %rdi
    movq %rax, %rdi
    movq (%rsp), %rsi
    movq 8(%rsp), %rdx
    movq 16(%rsp), %rcx
    movq 24(%rsp), %r8
    call syscall_dispatch
    movq 32(%rsp), %r11
    movq 40(%rsp), %rcx
    addq $48, %rsp
    movq user_rsp_slot(%rip), %r10
    movq %r10, %rsp
    pushq $0x1b
    pushq %r10
    pushq %r11
    pushq $0x23
    pushq %rcx
    iretq

    .global isr_default
isr_default:
    pushq $0
    pushq $255
    jmp exception_common
    .global isr_page_fault
isr_page_fault:
    pushq $14
    jmp exception_common
    .global isr_general_protection
isr_general_protection:
    pushq $13
exception_common:
    pushq %rax; pushq %rcx; pushq %rdx; pushq %rsi; pushq %rdi
    pushq %r8; pushq %r9; pushq %r10; pushq %r11
    movq %rsp, %rdi
    call exception_report
1:  cli; hlt; jmp 1b

    .global isr_timer
isr_timer:
    pushq $0
    pushq $32
    pushq %rax; pushq %rcx; pushq %rdx; pushq %rsi; pushq %rdi
    pushq %r8; pushq %r9; pushq %r10; pushq %r11
    movq %rsp, %rdi
    call timer_handler
    popq %r11; popq %r10; popq %r9; popq %r8
    popq %rdi; popq %rsi; popq %rdx; popq %rcx; popq %rax
    addq $16, %rsp
    iretq
    .global isr_keyboard
isr_keyboard:
    pushq $0
    pushq $33
    pushq %rax; pushq %rcx; pushq %rdx; pushq %rsi; pushq %rdi
    pushq %r8; pushq %r9; pushq %r10; pushq %r11
    movq %rsp, %rdi
    call keyboard_handler
    popq %r11; popq %r10; popq %r9; popq %r8
    popq %rdi; popq %rsi; popq %rdx; popq %rcx; popq %rax
    addq $16, %rsp
    iretq

    .section .bss
    .align 16
syscall_stack: .skip 65536
syscall_stack_top:
user_rsp_slot: .quad 0
user_stack: .skip 16384
user_stack_top:
boot_stack: .skip 65536
boot_stack_top:
linux_utsbuf: .skip 512
linux_readbuf: .skip 16
    .globl syscall_stack_top, user_stack_top, boot_stack_top, linux_utsbuf, linux_readbuf
"#, options(att_syntax));

#[repr(C, align(4096))]
pub(crate) struct PageTables {
    pml4: [u64; 512],
    pdpt: [u64; 512],
    pd: [u64; 512],
}

#[no_mangle]
pub(crate) static mut PAGE_TABLES: PageTables = PageTables {
    pml4: [0; 512], pdpt: [0; 512], pd: [0; 512],
};
