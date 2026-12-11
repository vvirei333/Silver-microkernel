# Power, thermal and memory-pressure policy

Silver separates **mechanism** (kernel) from **policy** (EL0). Power
management follows the same rule as binder: the kernel dispatches resources
and enforces limits, while the personality decides *when* and *why*.

Two EL0 daemons own the policy:

| daemon    | responsibility |
|-----------|----------------|
| `dragon`  | energy state, charge-rate policy, Jetsam-style freeze/ thaw |
| `chimera` | battery chemistry, thermal model, charger/fuel-gauge relay |

`dragon` links against `chimera`: the charger driver sends raw measurements to
`chimera`, which publishes a validated `PowerReport` to the kernel; `dragon`
reads the kernel snapshot and chooses a charge rate or a power state. A
different personality can replace either daemon without touching the kernel.

## Kernel surface

`kernel/platform/pm.rs` holds only:

* the current power state (`active`, `idle`, `standby`);
* the last authenticated `PowerReport` (battery %, status, charger class,
  negotiated input current, voltage, temperature, flags);
* the requested charge mode (`off`, `trickle`, `slow`, `normal`, `fast`) and
  the derived current ceiling;
* shallow standby: park every other CPU, `WFI` on the caller, resume on the
  next interrupt.

It knows no fuel-gauge register, no charger topology and no battery curve. A
report with an out-of-range percentage or input current is clamped; a truncated
or malformed report from `chimera` is rejected instead of guessed.

`kernel/platform/power.rs` keeps the PSCI layer: `SYSTEM_OFF`, `SYSTEM_RESET`,
`CPU_ON` and the reserved `SYSTEM_SUSPEND` call. Deep suspend is not entered
implicitly: a successful PSCI suspend resumes at a firmware-provided entry
point, and the kernel has no resume vector yet, so `SYS_POWER_SUSPEND(1)`
fails closed rather than allowing a policy daemon to resume at address zero.

## Syscalls

| number | name | capability | meaning |
|--------|------|------------|---------|
| 117 | `SYS_TASK_FREEZE` | `CAP_FREEZE` on target | suspend a task, keep all resources |
| 118 | `SYS_TASK_THAW` | `CAP_FREEZE` on target | restore the exact prior state |
| 119 | `SYS_POWER_STATE` | — | current power state |
| 120 | `SYS_POWER_INFO` | — | `PowerInfo` snapshot |
| 121 | `SYS_POWER_REPORT` | global `CAP_POWER` | publish measurements |
| 122 | `SYS_POWER_CHARGE` | global `CAP_POWER` | request a charge rate |
| 123 | `SYS_POWER_SUSPEND` | global `CAP_POWER` | `0` shallow standby, `1` reserved |
| 124 | `SYS_PM_STATS` | — | freeze/thaw/kill event totals |
| 125 | `SYS_TASK_FREEZE_ID` | global `CAP_POLICY` | freeze any live task by id |
| 126 | `SYS_TASK_THAW_ID` | global `CAP_POLICY` | thaw any frozen task by id |

`CAP_FREEZE` is deliberately separate from `CAP_KILL`: a memory policy daemon
must be able to suspend a background app without being able to destroy it.
`CAP_POLICY` is the global counterpart used by `dragon` itself: it may freeze
or thaw any task by id, but it is outside `CAP_ALL`, so it is never inherited
through a spawn handle. The shell holds it only to delegate it to `dragon`.
Both live in `CAP_TARGET_BITS` and are delegated by an ordinary spawn handle,
so a supervisor can hand `dragon` exactly the tasks it may freeze.

## Freeze semantics

A frozen task is never dispatched, but nothing is released: address space, file
descriptors, heap, DMA and timer state stay intact. The scheduler records the
state the task had in `resume_state`:

* `Running`/`Ready` → thaws as `Ready`;
* `Blocked` → stays in its wait queue; if the wait completes while frozen the
  task records "runnable" but is not enqueued until thaw;
* `Sleeping(deadline)`/`BlockedUntil(deadline)` → the deadline still expires
  while frozen; thaw makes the task ready if it has passed;
* a task that blocks *after* being frozen keeps `Frozen` and records the new
  wait, so the freeze cannot be lost by a syscall in flight.

`Stopped` is a different state: it is the console/debugger hand-off and keeps
its own resume rules.

## Charging

Charge rates are a request, not a hardware command:

1. the port driver reports cable type (`SDP`, `DCP`, `CDP`, `PD`, wireless) and
   the negotiated input limit;
2. `chimera` validates the measurement and publishes it;
3. `dragon` picks a mode from battery level, temperature and cable class;
4. the charger driver enforces the resulting ceiling in hardware.

Default ceilings are `trickle` 100 mA, `slow` 500 mA, `normal` 1.5 A and
`fast` 3 A, and the effective limit is always `min(policy, negotiated input)`.
Fast charging is never requested above 80 % or at high temperature; the
thresholds are policy constants in `dragon`, not kernel code.

## Standby and idle

* **Idle** — the normal per-CPU idle task: `WFI` between timer ticks.
* **Standby** — `SYS_POWER_SUSPEND(0)`: APs are parked through the existing
  quiesce protocol, the caller executes `WFI`, and everyone resumes on the next
  interrupt. Devices stay powered and wake sources stay armed.
* **Deep suspend (reserved)** — `PSCI SYSTEM_SUSPEND` exists in the PSCI layer
  but has no resume vector or per-CPU save/restore yet. It is not reachable
  from EL0 until that contract is implemented and tested.

## Console surface (`howl`)

```
power                 # state, battery, charger, negotiated/effective current, temperature
dragon status         # RAM free, live task states, froze/thawed/killed totals, suspended list
dragon reclaim        # run one Jetsam pass now (freeze the newest eligible app)
dragon thaw           # resume every task dragon suspended
chimera battlevel     # "chimera battlevel - 84%" (also accepts -battlevel)
freeze <cap>          # CAP_FREEZE on the target
thaw <cap>
bg dragon             # start the policy daemon
bg chimera            # start the measurement relay
```

`dragon status` derives *live* counts from `SYS_TASK_LIST` and reads the
monotonic `SYS_PM_STATS` counters, so it never allocates a kernel-side report
just to be inspected.

## Memory pressure (Jetsam analogue)

1. the frame allocator publishes `normal` / `warning` / `critical`;
2. `dragon` reacts according to its own policy (the skeleton logs a reclaim
   request and leaves victim selection explicit);
3. a victim is suspended with `SYS_TASK_FREEZE_ID`, not killed: its pages stay
   resident, so a foreground return is instant;

Victim selection is an **allowlist** of app-like programs (`ls`, `cat`, `echo`,
`say`, `sl`, `utils`, `wolfser`, `bigdir`, `bigfile`, dynamically loaded
apps). Kernel tasks, idle contexts, supervisors, the shell, drivers, the
binder broker and the two power daemons are never candidates, even if their
state looks runnable. Newest-first is a policy choice: background apps are
spawned after the boot services. `dragon` keeps the id of everything it froze
so `dragon thaw` can restore exactly that set; thawing is explicit, not driven
by pressure easing.
4. if memory stays critical, the supervisor may reclaim with `SYS_KILL` or
   terminate through the normal exit path.

Freeze is not a substitute for swap or compression: it buys time by stopping
background execution. Reclaiming the pages of a frozen task is a later policy
step (state discard + relaunch) and is deliberately not in this skeleton.

## What is intentionally not here

* No battery chemistry, charge curve, thermal trip table or vendor GPIO in the
  kernel.
* No Android/Darwin `PowerManager` vocabulary in the ABI: the same primitives
  can back an Android power HAL, an iOS-like Jetsam policy or a Darwin daemon.
* No automatic killing. `dragon` may only suspend tasks it was delegated; a
  process that must die still goes through the explicit kill capability.
