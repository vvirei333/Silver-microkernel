//! Fixed-capacity Linux task metadata for the Limine x86 bring-up path.
//!
//! This stage owns Linux task metadata and records the current syscall frame.
//! Child slots can be reserved and published and the kernel has a frame
//! restore primitive, but no Linux syscall creates/schedules a child yet.

use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::aspace::AddressSpace;
use crate::syscall::{Ring3Context, SyscallFrame};

pub const MAX_TASKS: usize = 16;
const KERNEL_STACK_SIZE: usize = 64 * 1024;
const STACK_CANARY: u64 = 0x5354_4143_4b47_5541;

#[repr(C, align(4096))]
struct KernelStack([u8; KERNEL_STACK_SIZE]);

static mut TASK_KERNEL_STACKS: [KernelStack; MAX_TASKS] =
    [const { KernelStack([0; KERNEL_STACK_SIZE]) }; MAX_TASKS];

#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // lifecycle states are wired in as scheduling lands
#[repr(u8)]
pub enum TaskState {
    Empty = 0,
    Reserved = 1,
    Ready = 2,
    Running = 3,
    Blocked = 4,
    Zombie = 5,
    Reaping = 6,
}

pub struct TaskInfo {
    pub pid: u32,
    pub parent_pid: u32,
    pub state: TaskState,
    pub cr3: u64,
    pub has_context: bool,
    pub owns_address_space: bool,
    pub kernel_stack_top: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct ResumeTask {
    pub context: Ring3Context,
    pub cr3: u64,
    pub kernel_stack_top: u64,
}

#[derive(Clone, Copy)]
struct TaskSlot {
    pid: u32,
    parent_pid: u32,
    state: TaskState,
    context: Option<Ring3Context>,
    owns_address_space: bool,
    cr3: u64,
    kernel_stack_top: u64,
}

const EMPTY: TaskSlot = TaskSlot {
    pid: 0,
    parent_pid: 0,
    state: TaskState::Empty,
    context: None,
    owns_address_space: false,
    cr3: 0,
    kernel_stack_top: 0,
};

#[derive(Clone, Copy)]
struct ReadyQueue {
    entries: [usize; MAX_TASKS],
    head: usize,
    len: usize,
}

impl ReadyQueue {
    const fn new() -> Self {
        Self {
            entries: [0; MAX_TASKS],
            head: 0,
            len: 0,
        }
    }

    fn enqueue(&mut self, index: usize) -> bool {
        if (0..self.len).any(|offset| self.entries[(self.head + offset) % MAX_TASKS] == index) {
            return true;
        }
        if self.len == MAX_TASKS {
            return false;
        }
        let tail = (self.head + self.len) % MAX_TASKS;
        self.entries[tail] = index;
        self.len += 1;
        true
    }

    fn remove(&mut self, index: usize) -> bool {
        let Some(offset) =
            (0..self.len).find(|&offset| self.entries[(self.head + offset) % MAX_TASKS] == index)
        else {
            return false;
        };
        for current in offset..self.len - 1 {
            let from = (self.head + current + 1) % MAX_TASKS;
            let to = (self.head + current) % MAX_TASKS;
            self.entries[to] = self.entries[from];
        }
        self.len -= 1;
        true
    }

    fn pop(&mut self) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let index = self.entries[self.head];
        self.head = (self.head + 1) % MAX_TASKS;
        self.len -= 1;
        Some(index)
    }
}

struct Table {
    locked: AtomicBool,
    current: AtomicUsize,
    next_pid: UnsafeCell<u32>,
    ready: UnsafeCell<ReadyQueue>,
    spaces: UnsafeCell<[Option<AddressSpace>; MAX_TASKS]>,
    slots: UnsafeCell<[TaskSlot; MAX_TASKS]>,
}

unsafe impl Sync for Table {}

impl Table {
    const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
            current: AtomicUsize::new(usize::MAX),
            next_pid: UnsafeCell::new(2),
            ready: UnsafeCell::new(ReadyQueue::new()),
            spaces: UnsafeCell::new([const { None }; MAX_TASKS]),
            slots: UnsafeCell::new([EMPTY; MAX_TASKS]),
        }
    }

    fn lock(&self) {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
    }

    fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

static TABLE: Table = Table::new();

fn prepare_kernel_stack(index: usize) -> u64 {
    let base = core::ptr::addr_of_mut!(TASK_KERNEL_STACKS).cast::<u8>();
    let stack = unsafe { base.add(index * KERNEL_STACK_SIZE) };
    unsafe { core::ptr::write_volatile(stack.cast::<u64>(), STACK_CANARY) };
    stack as u64 + KERNEL_STACK_SIZE as u64
}

fn kernel_stack_valid(index: usize) -> bool {
    if index >= MAX_TASKS {
        return false;
    }
    let base = core::ptr::addr_of!(TASK_KERNEL_STACKS).cast::<u8>();
    let stack = unsafe { base.add(index * KERNEL_STACK_SIZE) };
    unsafe { core::ptr::read_volatile(stack.cast::<u64>()) == STACK_CANARY }
}

pub fn initialize_linux_init(entry: u64, argument: u64, user_rsp: u64) -> bool {
    let cr3: u64;
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    }
    let context = Ring3Context {
        frame: SyscallFrame {
            rdi: argument,
            rsi: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0x202,
            rcx: entry,
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            rbp: 0,
            rbx: 0,
            rax: 0,
        },
        rsp: user_rsp,
    };
    TABLE.lock();
    let slots = unsafe { &mut *TABLE.slots.get() };
    let index = 0;
    // Do not silently replace a live task if a future boot path enters this
    // helper twice. The single-task bring-up path currently calls it once.
    if slots[index].state != TaskState::Empty {
        TABLE.unlock();
        return false;
    }
    let kernel_stack_top = prepare_kernel_stack(index);
    slots[index] = TaskSlot {
        pid: 1,
        parent_pid: 0,
        state: TaskState::Running,
        context: Some(context),
        owns_address_space: false,
        cr3,
        kernel_stack_top,
    };
    TABLE.current.store(index, Ordering::Release);
    TABLE.unlock();
    crate::interrupts::set_kernel_stack_top(kernel_stack_top)
}

pub fn save_current(context: Ring3Context) -> bool {
    TABLE.lock();
    let index = TABLE.current.load(Ordering::Acquire);
    if index >= MAX_TASKS {
        TABLE.unlock();
        return false;
    }
    let slot = unsafe { &mut (*TABLE.slots.get())[index] };
    let valid = slot.state == TaskState::Running && kernel_stack_valid(index);
    if valid {
        slot.context = Some(context);
    }
    TABLE.unlock();
    valid
}

/// Reserve a PID and task-table slot for a child of `parent_pid`.
/// The returned task remains Reserved until it receives a validated context.
#[allow(dead_code)] // called when vfork/fork starts creating actual children
pub fn reserve_child(parent_pid: u32) -> Option<u32> {
    TABLE.lock();
    let slots = unsafe { &mut *TABLE.slots.get() };
    let parent_exists = slots.iter().any(|slot| {
        slot.pid == parent_pid
            && matches!(
                slot.state,
                TaskState::Ready | TaskState::Running | TaskState::Blocked
            )
    });
    let free_index = slots.iter().position(|slot| slot.state == TaskState::Empty);
    if !parent_exists || free_index.is_none() {
        TABLE.unlock();
        return None;
    }

    // At most MAX_TASKS PIDs are occupied. Looking at MAX_TASKS + 1
    // candidates therefore finds a free nonzero PID whenever a slot exists.
    let next_pid = unsafe { &mut *TABLE.next_pid.get() };
    let mut candidate = (*next_pid).max(2);
    let mut selected = None;
    for _ in 0..=MAX_TASKS {
        if candidate < 2 {
            candidate = 2;
        }
        if !slots
            .iter()
            .any(|slot| slot.state != TaskState::Empty && slot.pid == candidate)
        {
            selected = Some(candidate);
            break;
        }
        candidate = candidate.wrapping_add(1);
    }
    let Some(pid) = selected else {
        TABLE.unlock();
        return None;
    };
    *next_pid = pid.wrapping_add(1).max(2);
    let index = free_index.unwrap();
    let kernel_stack_top = prepare_kernel_stack(index);
    slots[index] = TaskSlot {
        pid,
        parent_pid,
        state: TaskState::Reserved,
        context: None,
        owns_address_space: false,
        cr3: 0,
        kernel_stack_top,
    };
    TABLE.unlock();
    Some(pid)
}

/// Publish a reserved task after its address space and user frame are ready.
#[allow(dead_code)] // called by the first real fork/exec implementation
pub fn publish_child(pid: u32, context: Ring3Context, address_space: AddressSpace) -> bool {
    if !valid_context(context) {
        return false;
    }
    TABLE.lock();
    let slots = unsafe { &mut *TABLE.slots.get() };
    let Some(index) = slots
        .iter()
        .position(|slot| slot.pid == pid && slot.state == TaskState::Reserved)
    else {
        TABLE.unlock();
        return false;
    };
    let parent_pid = slots[index].parent_pid;
    if !slots.iter().any(|parent| {
        parent.pid == parent_pid
            && matches!(
                parent.state,
                TaskState::Ready | TaskState::Running | TaskState::Blocked
            )
    }) {
        TABLE.unlock();
        return false;
    }
    let ready = unsafe { &mut *TABLE.ready.get() };
    if !ready.enqueue(index) {
        TABLE.unlock();
        return false;
    }
    slots[index].context = Some(context);
    slots[index].cr3 = address_space.root_physical();
    let spaces = unsafe { &mut *TABLE.spaces.get() };
    spaces[index] = Some(address_space);
    slots[index].owns_address_space = true;
    slots[index].state = TaskState::Ready;
    TABLE.unlock();
    true
}

/// Apply a lifecycle transition without switching execution contexts.
#[allow(dead_code)] // scheduler will own these transitions
pub fn transition(pid: u32, next: TaskState) -> bool {
    TABLE.lock();
    let slots = unsafe { &mut *TABLE.slots.get() };
    let Some(index) = slots.iter().position(|slot| slot.pid == pid) else {
        TABLE.unlock();
        return false;
    };
    let current_index = TABLE.current.load(Ordering::Acquire);
    let current_state = slots[index].state;
    let allowed = matches!(
        (current_state, next),
        (TaskState::Running, TaskState::Ready)
            | (TaskState::Running, TaskState::Blocked)
            | (TaskState::Running, TaskState::Zombie)
            | (TaskState::Blocked, TaskState::Ready)
    );
    if !allowed || (next == TaskState::Ready && !unsafe { &mut *TABLE.ready.get() }.enqueue(index))
    {
        TABLE.unlock();
        return false;
    }
    if next == TaskState::Zombie {
        unsafe { &mut *TABLE.ready.get() }.remove(index);
    }
    slots[index].state = next;
    if current_index == index && next != TaskState::Running {
        TABLE.current.store(usize::MAX, Ordering::Release);
    }
    TABLE.unlock();
    true
}

/// Select the next Ready task, attach its CPU stack and address-space root,
/// and return the frame that the caller should restore into ring 3.
#[allow(dead_code)] // called when the scheduler starts dispatching children
pub fn schedule_next() -> Option<ResumeTask> {
    TABLE.lock();
    if TABLE.current.load(Ordering::Acquire) < MAX_TASKS {
        TABLE.unlock();
        return None;
    }
    let slots = unsafe { &mut *TABLE.slots.get() };
    let ready = unsafe { &mut *TABLE.ready.get() };
    let Some(index) = ready.pop() else {
        TABLE.unlock();
        return None;
    };
    let slot = &mut slots[index];
    if slot.state != TaskState::Ready
        || slot.context.is_none()
        || slot.cr3 == 0
        || !kernel_stack_valid(index)
    {
        let _ = ready.enqueue(index);
        TABLE.unlock();
        return None;
    }
    let pid = slot.pid;
    let resume = ResumeTask {
        context: slot.context.unwrap(),
        cr3: slot.cr3,
        kernel_stack_top: slot.kernel_stack_top,
    };
    slot.state = TaskState::Running;
    TABLE.current.store(index, Ordering::Release);
    TABLE.unlock();

    if !crate::interrupts::set_kernel_stack_top(resume.kernel_stack_top) {
        TABLE.lock();
        let slots = unsafe { &mut *TABLE.slots.get() };
        if slots[index].pid == pid && slots[index].state == TaskState::Running {
            slots[index].state = TaskState::Ready;
            TABLE.current.store(usize::MAX, Ordering::Release);
            let _ = unsafe { &mut *TABLE.ready.get() }.enqueue(index);
        }
        TABLE.unlock();
        return None;
    }
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) resume.cr3, options(nostack, preserves_flags));
    }
    Some(resume)
}

/// Enter the next ready task through the assembly ring3 restore trampoline.
#[allow(dead_code)] // called by cooperative and timer scheduler paths
pub fn schedule_and_enter_next() -> ! {
    let Some(next) = schedule_next() else {
        crate::interrupts::halt_forever();
    };
    unsafe { crate::syscall::restore_ring3(next.context) }
}

/// Release a never-published reservation or a reaped Zombie slot.
#[allow(dead_code)] // wait4/reap will call this once child exit is implemented
pub fn release(pid: u32) -> bool {
    TABLE.lock();
    let slots = unsafe { &mut *TABLE.slots.get() };
    let Some(index) = slots.iter().position(|slot| slot.pid == pid) else {
        TABLE.unlock();
        return false;
    };
    if !matches!(slots[index].state, TaskState::Reserved | TaskState::Zombie)
        || TABLE.current.load(Ordering::Acquire) == index
        || slots
            .iter()
            .any(|slot| slot.state != TaskState::Empty && slot.parent_pid == pid)
    {
        TABLE.unlock();
        return false;
    }
    let owns_address_space = slots[index].owns_address_space;
    if owns_address_space {
        slots[index].state = TaskState::Reaping;
        let address_space = unsafe { &mut *TABLE.spaces.get() }[index].take();
        TABLE.unlock();
        let Some(mut address_space) = address_space else {
            TABLE.lock();
            let slots = unsafe { &mut *TABLE.slots.get() };
            slots[index].state = TaskState::Zombie;
            slots[index].owns_address_space = false;
            TABLE.unlock();
            return false;
        };
        if address_space.release().is_err() {
            TABLE.lock();
            let slots = unsafe { &mut *TABLE.slots.get() };
            let spaces = unsafe { &mut *TABLE.spaces.get() };
            if slots[index].pid == pid && slots[index].state == TaskState::Reaping {
                slots[index].state = TaskState::Zombie;
                slots[index].owns_address_space = true;
                spaces[index] = Some(address_space);
            }
            TABLE.unlock();
            return false;
        }
        TABLE.lock();
        let slots = unsafe { &mut *TABLE.slots.get() };
        if slots[index].pid != pid || slots[index].state != TaskState::Reaping {
            TABLE.unlock();
            return false;
        }
    }
    slots[index] = EMPTY;
    TABLE.unlock();
    true
}

fn valid_context(context: Ring3Context) -> bool {
    context.rsp >= 0x10000
        && context.rsp < 0x0000_8000_0000_0000
        && context.frame.rcx < 0x0000_8000_0000_0000
}

pub fn current_info() -> Option<TaskInfo> {
    TABLE.lock();
    let index = TABLE.current.load(Ordering::Acquire);
    if index >= MAX_TASKS {
        TABLE.unlock();
        return None;
    }
    let slot = unsafe { (*TABLE.slots.get())[index] };
    TABLE.unlock();
    (slot.state != TaskState::Empty).then_some(TaskInfo {
        pid: slot.pid,
        parent_pid: slot.parent_pid,
        state: slot.state,
        cr3: slot.cr3,
        has_context: slot.context.is_some(),
        owns_address_space: slot.owns_address_space,
        kernel_stack_top: slot.kernel_stack_top,
    })
}
