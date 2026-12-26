//! Boot stub module: Multiboot1 header, 32-bit setup, identity paging,
//! long-mode entry, exception/syscall stubs, the embedded ring3 and Linux
//! test programs, and the page-table pages they run on.
//!
//! Split out of `main.rs` as the first module of the arch restructuring
//! tracked in `docs/ARCH_MAP.md`: everything here is x86_64-only machine
//! bring-up with no shell or loader policy.

core::arch::global_asm!(
    r#"
    .code32
    .section .text.boot, "ax"
    .align 4
    .global _multiboot_header
_multiboot_header:
    .long 0x1BADB002          // Multiboot 1 magic
    .long 0                   // flags: ELF addresses are authoritative
    .long -0x1BADB002         // checksum: magic + flags + checksum == 0
    .long 0, 0, 0, 0, 0       // header_addr, load_addr, load_end, bss_end, entry (0 = ELF entry)

.global _start
_start:
    cli
    movl %ebx, %ebp           // Multiboot info pointer -> rdi in long mode
    movl $boot_stack_top, %esp

    // Zero the page tables (PML4 page + PDPT page live at PAGE_TABLES).
    movl $PAGE_TABLES, %edi
    movl $3072, %ecx          // 3 pages * 4096 / 4
    xorl %eax, %eax
    rep stosl

    // PML4[0] -> PDPT; PDPT[i] -> 2 MiB page i (identity, RW, present).
    movl $(PAGE_TABLES + 4096), %eax
    orl $7, %eax                // present | RW | U/S (all levels need U/S for ring3)
    movl %eax, PAGE_TABLES
    movl $0x83, %eax          // present | writable | huge page (1 GiB entries)
    movl $(PAGE_TABLES + 4096), %edi
    movl $512, %ecx
1:  movl %eax, (%edi)
    movl $0, 4(%edi)
    addl $0x40000000, %eax
    addl $8, %edi
    loop 1b

    // Subdivide PDPT0[1] (the 1 GiB identity entry at phys 1 GiB) into a
    // PD table of 2 MiB pages, so the ELF loader can remap the single
    // 2 MiB chunk at VA 0x4000_0000 onto its DRAM pool (the identity phys
    // there is the PCI hole). Other PDPT0 entries stay 1 GiB huge pages.
    movl $(PAGE_TABLES + 8192), %eax
    orl $3, %eax
    movl %eax, PAGE_TABLES + 4104
    movl $0x40000083, %eax        // phys 1 GiB | present|RW|huge
    movl $(PAGE_TABLES + 8192), %edi
    movl $512, %ecx
2:  movl %eax, (%edi)
    movl $0, 4(%edi)
    addl $0x200000, %eax
    addl $8, %edi
    loop 2b

    movl $PAGE_TABLES, %eax
    movl %eax, %cr3

    // PAE on, then long mode in EFER.
    movl %cr4, %eax
    orl $0x20, %eax           // CR4.PAE
    movl %eax, %cr4
    movl $0xC0000080, %ecx    // EFER MSR
    rdmsr
    orl $0x100, %eax          // EFER.LME
    wrmsr

    // Enter long mode: paging + protection together.
    movl %cr0, %eax
    orl $0x80000001, %eax     // CR0.PG | CR0.PE
    movl %eax, %cr0

    lgdt gdt64_descriptor
    ljmp $0x10, $long_mode_entry

    .code64
long_mode_entry:
    movw $0x08, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movw %ax, %fs
    movw %ax, %gs
    lea boot_stack_top(%rip), %rsp
    movq %rbp, %rdi           // Multiboot info pointer
    call kmain
1:  hlt
    jmp 1b

    .global isr_general_protection
isr_general_protection:
    // #GP supplies an error code before entering this stub.
    pushq $13
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call exception_report
1:  cli
    hlt
    jmp 1b

    .align 8
gdt64:
    .quad 0                   // 0x00 null
    .quad 0x00CF92000000FFFF  // 0x08 kernel data64 (idx1)
    .quad 0x00AF9A000000FFFF  // 0x10 kernel code64: L=1, R/X (idx2)
    .quad 0x00CFF2000000FFFF  // 0x18 user data64, ring3 (idx3) -> 0x1B
    .quad 0x00AFFA000000FFFF  // 0x20 user code64: L=1, ring3 (idx4) -> 0x23
gdt64_descriptor:
    .word gdt64_descriptor - gdt64 - 1
    .long gdt64

    // ---- syscall entry (ring3 -> ring0 via `syscall`) -------------------
    // STAR was programmed by kmain: CS=kernel code (0x10), sysret CS=+16
    // (user code 0x20|3), sysret SS=+8 (user data 0x18|3).
    // Entry stack is the USER stack; switch to the syscall kernel stack,
    // stash the user RSP, shuffle args to the SysV handler ABI
    // (num=rdi, a0=rsi, a1=rdx, a2=rcx, a3=r8), call, then sysretq.
    .section .text, "ax"
    .global syscall_entry
syscall_entry:
    movq %rsp, USER_RSP(%rip)
    lea syscall_stack_top(%rip), %rsp
    pushq %rcx                // return RIP (restored for sysret)
    pushq %r11                // return RFLAGS
    pushq %r10                // a3
    pushq %rdx                // a2
    pushq %rsi                // a1
    pushq %rdi                // a0
    movq %rax, %rdi           // syscall number
    movq (%rsp), %rsi         // a0
    movq 8(%rsp), %rdx        // a1
    movq 16(%rsp), %rcx       // a2
    movq 24(%rsp), %r8        // a3
    call syscall_dispatch
    addq $32, %rsp            // drop the four arg copies
    popq %r11                 // return RFLAGS
    popq %rcx                 // return RIP
    // Return with an explicit iret frame. This keeps the user selectors and
    // RFLAGS visible and avoids relying on SYSRET selector arithmetic while
    // the runtime GDT is still a fixed early-boot table.
    movq USER_RSP(%rip), %r10
    pushq $0x1B                 // user data, RPL3
    pushq %r10                  // user RSP
    pushq %r11                  // user RFLAGS
    pushq $0x23                 // user code, RPL3
    pushq %rcx                  // user RIP
    iretq

    // ---- default exception stub ------------------------------------------
    // CPU pushes [rip, cs, rflags] (+rsp/ss from ring3); the stub adds a
    // dummy error word and vector 255, saves the scratch bank, and calls
    // the Rust reporter, which prints and halts.
    .global isr_default
isr_default:
    pushq $0                  // dummy error code
    pushq $255                // vector placeholder
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call exception_report
1:  cli
    hlt
    jmp 1b

    // Page fault has a CPU-pushed error code already; do not add the dummy
    // word used by isr_default or the saved RIP frame becomes misaligned.
    .global isr_page_fault
isr_page_fault:
    pushq $14
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call exception_report
1:  cli
    hlt
    jmp 1b

    // Timer IRQ stub (vector 32 after PIC remap): same register frame as
    // `isr_default`, but returns via iretq after the Rust handler EOIs.
    .global isr_timer
isr_timer:
    pushq $0
    pushq $32
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call timer_handler
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rdi
    popq %rsi
    popq %rdx
    popq %rcx
    popq %rax
    addq $16, %rsp
    iretq

    // Keyboard IRQ1 stub (vector 33): same frame/restore as the timer.
    .global isr_keyboard
isr_keyboard:
    pushq $0
    pushq $33
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call keyboard_handler
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rdi
    popq %rsi
    popq %rdx
    popq %rcx
    popq %rax
    addq $16, %rsp
    iretq

    // ---- embedded ring3 test program --------------------------------------
    // Prints via SYS 6 (ptr=rdi, len=rsi), checks SYS 7 (whoami) == 42,
    // then SYS 1 (exit marker) and spins. The kernel reports each syscall
    // on COM1; QEMU is stopped by the harness timeout.
    .global user_test_entry
user_test_entry:
    movq $6, %rax
    leaq user_msg(%rip), %rdi
    movq $(user_msg_end - user_msg), %rsi
    syscall
    movq $7, %rax
    syscall
    cmpq $42, %rax
    jne 2f
    movq $1, %rax
    syscall
1:  jmp 1b
2:  jmp 2b

    // Linux-personality test: Linux x86_64 syscall numbers, not Silver's.
    // write(1, msg, len) then exit(60) with status 7.
    .global linux_test_entry
linux_test_entry:
    movq $1, %rax
    movq $1, %rdi
    leaq linux_msg(%rip), %rsi
    movq $(linux_msg_end - linux_msg), %rdx
    syscall
    movq $63, %rax                  // uname(&utsbuf)
    leaq linux_utsbuf(%rip), %rdi
    syscall
    movq $0, %rax                   // read(0, &readbuf, 1)
    movq $0, %rdi
    leaq linux_readbuf(%rip), %rsi
    movq $1, %rdx
    syscall
    cmpq $1, %rax
    jne 2f
    movq $1, %rax                   // write(1, &readbuf, 1): echo the byte
    movq $1, %rdi
    leaq linux_readbuf(%rip), %rsi
    movq $1, %rdx
    syscall
    movq $231, %rax                 // exit_group(3)
    movq $3, %rdi
    syscall
1:  jmp 1b
2:  jmp 2b

    .section .rodata
linux_msg:
    .ascii "hello from linux personality\r\n"
linux_msg_end:
user_msg:
    .ascii "hello from ring3 via syscall\r\n"
user_msg_end:

    .section .bss
    .align 16
    .global syscall_stack
syscall_stack:
    .skip 65536
    .global syscall_stack_top
syscall_stack_top:
    .global user_stack
user_stack:
    .skip 16384
    .global user_stack_top
user_stack_top:
    .global boot_stack
boot_stack:
    .skip 65536
    .global boot_stack_top
boot_stack_top:
    .global linux_utsbuf
linux_utsbuf:
    .skip 512
    .global linux_readbuf
linux_readbuf:
    .skip 16
"#,
    options(att_syntax)
);

// Page tables (PML4 + PDPT) zeroed by the stub above.
#[repr(C, align(4096))]
#[allow(dead_code)]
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
