//! Long-mode-only entry and interrupt stubs for the Limine image.
//! The Multiboot 32-bit setup remains isolated in `boot.rs`.

core::arch::global_asm!(
    r#"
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
    movq %rsp, USER_RSP(%rip)
    movq CURRENT_SYSCALL_STACK_TOP(%rip), %rsp
    pushq %rax
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    pushq %rcx
    pushq %r11
    pushq %r10
    pushq %r9
    pushq %r8
    pushq %rdx
    pushq %rsi
    pushq %rdi
    movq %rax, %rdi
    movq 0(%rsp), %rsi
    movq 8(%rsp), %rdx
    movq 16(%rsp), %rcx
    // Linux syscall ABI: arg3 is R10 and arg4 (mmap fd) is R8.
    movq 40(%rsp), %r8
    movq 24(%rsp), %r9
    // arg5 (mmap file offset) is R9 in the Linux ABI and the seventh C
    // argument to syscall_dispatch. Pass it after the eighth frame pointer.
    // Keep the 15-register frame 16-byte aligned before the C call. The
    // frame starts one word above the temporary alignment pad.
    subq $8, %rsp
    leaq 8(%rsp), %rax
    pushq %rax
    pushq 48(%rsp)
    call syscall_dispatch
    addq $24, %rsp
    cmpq $0, LINUX_EXEC_RIP(%rip)
    je 1f
    movq LINUX_EXEC_RIP(%rip), %rcx
    movq LINUX_EXEC_RSP(%rip), %r10
    // Consume the one-shot exec request before entering the new image.
    // Keeping the flag set would redirect every later syscall back to the
    // loader and repeatedly restart the program at its initial entry.
    movq $0, LINUX_EXEC_RIP(%rip)
    movq $0, LINUX_EXEC_RSP(%rip)
    // The dynamic loader ABI passes rtld_fini in RDX. There is no loader
    // finalizer in this early single-task image, so it must be NULL rather
    // than the interrupted syscall's stale user register.
    xorq %rdx, %rdx
    movq %r10, %rsp
    pushq $0x1b
    pushq %r10
    pushq $0x202
    pushq $0x23
    pushq %rcx
    iretq

    .global restore_ring3_context
restore_ring3_context:
    // RDI = pointer to SyscallFrame, RSI = user RSP. Build an iretq frame,
    // restore every saved GPR, then enter the selected ring3 context.
    movq %rdi, %rax
    pushq $0x1b
    pushq %rsi
    pushq 48(%rax)
    pushq $0x23
    pushq 56(%rax)
    movq 0(%rax), %rdi
    movq 8(%rax), %rsi
    movq 16(%rax), %rdx
    movq 24(%rax), %r8
    movq 32(%rax), %r9
    movq 40(%rax), %r10
    movq 48(%rax), %r11
    movq 64(%rax), %r15
    movq 72(%rax), %r14
    movq 80(%rax), %r13
    movq 88(%rax), %r12
    movq 96(%rax), %rbp
    movq 104(%rax), %rbx
    movq 56(%rax), %rcx
    movq 112(%rax), %rax
    iretq

1:
    movq 48(%rsp), %r11
    movq 56(%rsp), %rcx
    movq 40(%rsp), %r10
    movq 32(%rsp), %r9
    movq 24(%rsp), %r8
    movq 16(%rsp), %rdx
    movq 8(%rsp), %rsi
    movq 0(%rsp), %rdi
    movq 64(%rsp), %r15
    movq 72(%rsp), %r14
    movq 80(%rsp), %r13
    movq 88(%rsp), %r12
    movq 96(%rsp), %rbp
    movq 104(%rsp), %rbx
    addq $120, %rsp
    movq USER_RSP(%rip), %rsp
    pushq $0x1b
    pushq USER_RSP(%rip)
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
user_stack: .skip 16384
user_stack_top:
boot_stack: .skip 65536
boot_stack_top:
linux_utsbuf: .skip 512
linux_readbuf: .skip 16
    .globl syscall_stack_top, user_stack_top, boot_stack_top, linux_utsbuf, linux_readbuf
"#,
    options(att_syntax)
);

#[repr(C, align(4096))]
pub(crate) struct PageTables {
    pml4: [u64; 512],
    pdpt: [u64; 512],
    pd: [u64; 512],
}

#[no_mangle]
pub(crate) static mut PAGE_TABLES: PageTables = PageTables {
    pml4: [0; 512],
    pdpt: [0; 512],
    pd: [0; 512],
};
