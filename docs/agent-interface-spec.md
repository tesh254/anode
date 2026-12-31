# Anode's hardware capabilities as an agent interface

Status: implemented in `anode-core/`, with the exceptions listed here. The
rest of this document is the design; where code and text differ, this list says
so.

- **The CLI has one more command.** `anode policy [read_only|supervised]` shows
  or sets the agent policy. A fresh install is `read_only`, and without this the
  only ways out were `anode grant` or editing the file. The desktop has the same
  choice under Settings → Agent. Choosing a mode ends every grant.
- **An operation outside a grant asks; it is not refused.** In `autonomous` mode
  anything the grant does not name behaves as it does in `supervised` mode.
- **Approvals can be remembered.** The desktop prompt offers "Allow always" as
  well as "Allow once". §9.2 says there is no "forever"; this is one, kept
  narrow. It covers one action on one board, or builds of one project, and is
  listed under Settings → Agent with a Revoke button. File reads, writes and
  removals are remembered separately. It is not offered for tool installs or for
  a board with no USB serial number. Flashing still needs its preview token.
- **Stopping a program ends its job.** §5.7 has `device.stop` report `port_busy`
  while a job holds the board. That still holds for a flash, but when the job is
  a `device.exec`, stop cancels it. A cancelled run resets the board, as a
  timed-out one does, and `details.board_reset` says whether that worked.
- **Run in the window has no time limit.** It lasts until Stop, or until the
  window closes. The limits in §5.2 apply to everyone else.
- **`identify` and `fs` wait by default**, like `flash`, `build`, `upload` and
  `run`. `--no-wait` returns the job id.
- **Upload confirmation is stricter than §4.5.** Under `supervised` a token is
  always required, because finding out whether the file exists would itself take
  the port.
- **A missing FQBN or ESP-IDF target** is `invalid_argument` with
  `details.reason` set to `fqbn_missing` or `idf_target_missing`; neither is in
  the closed set of §9.1.
- **An agent's `identify` does not suspend a REPL** held by the window. It
  returns `port_busy` naming the REPL. The window's own identify still does.
- **A board waiting in its bootloader is a device.** It has only a drive, so the
  drive's path stands in for the port and the key. It can be flashed and nothing
  else. `board_id` on a flash (`--board`) names the model for that write; it
  cannot be pinned. This is how a new Pico shows itself.
- **A board running Python is restarted into its bootloader** when a flash needs
  the drive. The user is asked to hold the button at the same time, in case it
  does not answer.
- **CircuitPython files go through its drive.** The board cannot write while a
  computer has the drive mounted, so `device.fs` and uploads use the drive
  directly, and folders are kept. A drive is matched to its board by the `UID`
  in `boot_out.txt`, which is the USB serial number and, on Espressif chips, the
  MAC. After a flash, `settle.confirmed` needs the drive to appear.
- **`device.fs` differs from §5.6 where a real board did.** `list` reports file
  sizes, because `mpremote fs ls` does print them; a directory is `null`. `read`
  copies the file instead of using `fs cat`, which turns every line ending into
  CRLF. `write` makes missing folders. A path problem is `invalid_argument` with
  `details.reason`: `no_such_file`, `is_directory`, `not_a_directory` or
  `not_text`.
- **Fixtures (§10.2)** cover esptool's `flash-id` and mpremote's `fs ls` only. The other captures need
  real tool output and have not been recorded.
- **Layer 3 (§10.2)** is `tests/desktop_hardware.rs` and `tests/hardware.rs`,
  which read `ANODE_TEST_PORT`. The first passed on an ESP32-S3 behind a CH343
  bridge. CircuitPython was checked by hand on an ESP32-S3 over its own USB, and a
  Raspberry Pi Pico with both runtimes. Every other board family is untested.
- **The Windows named pipe** has only been compiled.

Everything Anode can do to a microcontroller today is reachable only by a
person clicking in a GPUI window. This document specifies how that capability
is lifted out of the window and offered to a coding agent through three
surfaces: a local **server** that owns the machine's hardware, an **MCP
server** that an agent host speaks to, and a **CLI** that a human or a CI job
can drive.

The existing code is the substrate, not a sketch to be replaced. `src/boards.rs`
already resolves a USB descriptor into a board and is careful about how much
that proves; `src/esp.rs` already asks the silicon what it is, derives every
write setting from the answer, and reads a failure into a next step;
`src/device.rs` already drives every external tool; `src/toolchain.rs` already
knows where those tools hide from a process launched by the Dock. The work is
to give that code a process boundary, a job model, a lease that survives
across processes, and a wire format that does not throw away what it knows.

This document is scoped to hardware. The project-aware engineering surface —
circuits, components, breadboards, diagrams, BOMs — is specified separately in
[agent tools for board programming](agent-engineering-tools.md), and the
workspace tools already shipping over the in-app ACP bridge are in
[ACP integration](acp-integration.md). Where the two overlap (`anode_build`,
`anode_job_status`, `anode_board_status`) this document is the one that
describes the hardware behaviour, and the names here are the ones to keep.

---

## 1. The one idea this interface exists to preserve

A USB-UART bridge descriptor cannot identify the chip behind it. `1a86:55d3`
is a WCH CH343; it fronts an ESP32, an ESP32-S3, and a great many boards that
are not Espressif at all. `src/boards.rs` encodes this distinction in
`UsbId::shared` and refuses to resolve a shared descriptor past a chip family,
and `tests/flashing.rs` pins it against the actual board on the developer's
desk.

A GUI can be honest about this cheaply: it writes "best guess" next to the
board name and offers a picker. An API cannot, because the field is just a
string and a model reading it will treat `"board": "ESP32-S3"` as a fact. So
the wire format does not carry a board name without carrying how it was
arrived at, and every destructive operation re-checks that provenance at the
moment it runs.

Concretely, five things can tell us what is on a port, and they are not equal:

| Rank | Source | Wire value | What it proves |
| --- | --- | --- | --- |
| 1 | The user pinned it | `user_override` | Nothing physical, but it is their decision and it wins |
| 2 | The chip answered `esptool` | `esptool_probe` | The silicon family, revision, flash size, PSRAM, MAC |
| 2 | `boot_out.txt` on a mounted CIRCUITPY volume | `circuitpy_volume` | The board's own name and CircuitPython version |
| 2 | A REPL banner / `sys.implementation` | `repl_banner` | The runtime currently running |
| 3 | A product id only one board owns | `usb_product_id` | That board, assuming nobody cloned the descriptor |
| 4 | A shared bridge or vendor id | `usb_shared_descriptor` | A chip family at best, and often the wrong one |
| 5 | Nothing matched | — | Nothing |

`BoardMatch` already carries `exact`, `from_override`, `probed` and
`candidates`, and `BoardMatch::confidence()` already collapses them into one of
five phrases. The wire format keeps all of it (§3.2) rather than the phrase.

---

## 2. Architecture and process model

### 2.1 Crate split

Today `src/lib.rs` is one crate that depends on `gpui-kit`. A headless
Raspberry Pi has no window server, and a CI runner has no GPU; neither can link
GPUI, and both are places this interface has to work. So the first structural
change is a split:

```
anode-core/          no gpui-kit, no windowing
  boards.rs          moved as-is
  hardware.rs        moved, PortLeases reworked (§2.4)
  esp.rs             moved as-is
  device.rs          moved as-is
  toolchain.rs       moved as-is
  profiles.rs        moved as-is
  project.rs         moved as-is
  repl.rs            moved as-is
  recovery.rs        moved as-is
  diagnosis.rs       new: the unified failure taxonomy (§6.3)
  service/           new: HardwareService, jobs, policy, protocol (§2.3)
  transport/         new: socket server and client (§2.5)
anode/               the GUI binary; depends on anode-core
  workspace_state.rs views/ panels/ terminal/ agent/ theme.rs assets.rs
anode-mcp/           the MCP server; depends on anode-core (§7)
anode-cli/           the CLI; depends on anode-core (§8)
```

`anode-mcp` and `anode-cli` may ship as additional `[[bin]]` targets of
`anode-core` rather than separate crates — the point is only that neither can
reach `gpui-kit`. A `cargo build -p anode-core` on a machine with no display
has to succeed, and CI should assert that.

The move is mostly mechanical. `hardware.rs`, `recovery.rs` and parts of
`workspace_state.rs` use `pub(crate)` visibility that becomes `pub` at the
crate boundary; `recovery::RecoveryContext` and `hardware::PortLeases` in
particular are `pub(crate)` today and have to be public for a server to use
them.

`settings.rs` is the one file that does not move cleanly, and it has to be
split. `Settings` today mixes hardware state the service needs —
`board_overrides` (the pinned boards that produce `confidence: "pinned"`),
`fqbn_overrides`, `recent_boards`, `selected_port`, `last_profile_id` — with
GUI state the service must not depend on: `panel_layout` is a
`gpui_kit::component::dock::DockAreaState`, and `agent_chats` is an ACP
transcript. So `anode-core` gains `DeviceSettings` holding the first group,
persisted to the same `anode/settings.json` under `ANODE_CONFIG_DIR`, and the
GUI's `Settings` embeds it with `#[serde(flatten)]` so the on-disk file does
not change shape and an existing installation keeps its pinned boards. The
agent policy of §9.2 is a separate file for the same reason: it is written by
a different authority and must be readable without parsing GUI layout.

### 2.2 Who owns the hardware

A serial port is not shareable. Two `esptool` processes writing one chip
corrupt it; an open `mpremote` and an open `screen` on one port produce
interleaved garbage. Anode already knows this inside one process —
`hardware::PortLeases` is exactly this registry, and
`src/workspace_state.rs:1737` takes a lease before every device job. The
registry is `Arc<Mutex<HashSet<String>>>`, so it protects one process from
itself and nothing else.

The moment there is a server, there are at least two processes that both want
the port, and in practice there are more: the GUI, the server, the user's own
terminal running `mpremote`, and a stale `arduino-cli` that did not exit. So:

> **Exactly one process at a time is the *host*: it runs the
> `HardwareService`, listens on the socket, polls for ports, and performs
> device work. Every other Anode process is a *client* of the host. Leases are
> enforced below that, in the kernel, so that non-Anode processes are covered
> too.**

Host election is an exclusive `flock` on `$ANODE_RUNTIME_DIR/host.lock`:

- The GUI, at launch, tries to take the lock. If it succeeds it is the host and
  starts the listener. This keeps the GUI's current behaviour exactly as it is
  today for the common case: one developer, one window, boards attached.
- If the GUI finds the lock held (a daemon is already running), it becomes a
  client and routes its own device operations through the socket. The GUI then
  shows the daemon in its status area, because a user who cannot work out why
  their window is not driving the board directly has been failed.
- `anode serve` takes the lock and holds it, failing fast with
  `host_already_running` and printing the holder's pid if it cannot.
- Any client — `anode devices`, `anode-mcp`, a second CLI invocation — that
  finds no socket **auto-starts a host**: it spawns `anode serve --daemonize
  --idle-timeout 900`, waits up to 3 s for the socket to appear, and retries.
  A host started this way exits after 15 minutes with no connected clients and
  no running jobs, so a one-off `anode devices` does not leave a process
  behind.

Why the GUI is the preferred host rather than always a separate daemon: the
GUI already holds state a server cannot reconstruct — unsaved editor buffers,
the selected profile, the user's board overrides, a live REPL the user is
typing into — and routing everything through IPC to a daemon would mean the
GUI asking another process about its own buffers. The inverse (the daemon
hosting, the GUI as a thin client) is cleaner on paper and is listed as an open
question (§10), but it is a much larger change to `workspace_state.rs` and it
is not needed to make the agent surface work.

Why not "no host at all, every process drives hardware directly, leases
arbitrate": because job state, progress history and the chip-probe cache have
to live somewhere an agent can poll between MCP calls, and because a flash
whose owner exits mid-write leaves a board in an unknown state. A job needs an
owner that outlives the request.

### 2.3 The service

```rust
// anode-core/src/service/mod.rs
pub struct HardwareService {
    devices:   DeviceRegistry,   // polling, canonical_ports, generation counters
    catalog:   &'static [BoardDef],
    probes:    ProbeCache,       // device_key -> ChipProbe, as workspace_state does today
    overrides: HashMap<String, String>, // port_key -> board_id, from Settings
    leases:    LeaseRegistry,    // §2.4
    jobs:      JobRegistry,      // §5
    policy:    Policy,           // §9
    events:    EventBus,         // fan-out to subscribed clients
}
```

`DeviceRegistry` is the port poller lifted out of
`Workspace::start_port_polling` / `apply_port_snapshot`. It keeps the one-second
tick, runs `canonical_ports` over the `serialport` enumeration so the macOS
`tty`/`cu` aliases collapse, and maintains the `RecentBoard` history. It adds
one thing the GUI does not have: a **generation counter** per `device_key`,
incremented every time that key disappears and reappears. Generation is what
makes `device_changed` detectable (§9.3) — a port path can be reused by a
different physical board after a renumber, and `device_key` is stable only when
the board reports a USB serial number.

`ProbeCache` is `Workspace::chip_probes`: `HashMap<String, ChipProbe>` keyed by
`device_key`, with `ChipProbe::{Running, Found(ChipReport), Silent, Failed}`
unchanged. The eligibility rule in `Workspace::chip_probe_is_useful` moves here
verbatim, including its `ANODE_DISABLE_HARDWARE_PROBE` guard, because the rule
is correct and the reasons are already written down next to it.

The GUI keeps its `Workspace` struct and its panels. Where `Workspace` today
calls `device::flash_firmware` on a thread it spawned itself, it instead
submits a job to `HardwareService` and renders the job's events. That is the
refactor that makes the GUI and the agent see the same operations, the same
progress and the same leases, which is the point.

### 2.4 Leases that cross processes

`PortLeases` becomes a two-level lock.

```rust
// anode-core/src/leases.rs
pub enum LeaseKey {
    /// A physical board, as hardware::device_key computes it.
    Device(String),
    /// A mounted bootloader volume, which has no serial identity of its own.
    Volume(String),
}

pub struct LeaseHolder {
    pub pid: u32,
    pub process: String,        // "anode", "anode serve", "anode-cli"
    pub surface: Surface,       // Gui | Cli | Mcp | Acp
    pub operation: String,      // "flash firmware ESP32_GENERIC_S3"
    pub job_id: Option<JobId>,
    pub since_unix_ms: u64,
}

pub struct LeaseRegistry { /* in-process set + lock directory */ }

impl LeaseRegistry {
    pub fn acquire(&self, key: &LeaseKey, holder: LeaseHolder) -> Result<Lease, LeaseError>;
    pub fn holder(&self, key: &LeaseKey) -> Option<LeaseHolder>;
    pub fn held(&self) -> Vec<(LeaseKey, LeaseHolder)>;
}
```

The in-process half is today's `HashSet<String>` and is kept, because it is
free and it catches the common case without a syscall. The cross-process half
is one file per key under `$ANODE_RUNTIME_DIR/leases/`, named by a hex encoding
of the key, held with `flock(LOCK_EX | LOCK_NB)` for as long as the `Lease`
value lives, and containing the `LeaseHolder` as JSON.

`flock` and not a pid file, because the kernel releases a `flock` when the
holding process dies by any route, including `SIGKILL` and a panic. A lease
registry that needs its own stale-entry reaper is a lease registry that
deadlocks a user's board at 2am. The JSON payload is advisory: it is read to
answer "who has it", and a reader that finds a payload but can take the lock
treats the payload as stale and overwrites it.

`LeaseError::Busy(LeaseHolder)` carries the holder, so the port-busy error an
agent sees names the process. That is a direct improvement on today's message,
which says "another panel or the REPL" and cannot know whether it was actually
`screen` in a terminal.

Two limits worth stating plainly. First, `flock` is advisory and only binds
processes that ask for it: a user's `screen /dev/cu.usbmodem…` holds the device
without touching the lock directory, so a lease being free is not proof the
port is free. The service therefore still reports an `errno 16` from a tool as
`port_busy` (via `esp::diagnose`) and does not claim the lease registry
contradicts it. Second, `flock` on a network filesystem is unreliable; the
runtime directory must be local, which it is (§2.5).

### 2.5 Transport

**A Unix domain socket carrying newline-delimited JSON-RPC 2.0.**

Path, in order of preference:

1. `$ANODE_RUNTIME_DIR/anode.sock` when that variable is set (tests set it).
2. `$XDG_RUNTIME_DIR/anode/anode.sock` on Linux.
3. `~/Library/Application Support/anode/run/anode.sock` on macOS.
4. `$TMPDIR/anode-$UID/anode.sock` as a fallback when (3) would exceed the
   `sun_path` limit — 104 bytes on macOS, 108 on Linux — which a long home
   directory can do.

The directory is created `0700` and the socket `0600`.

Why a Unix socket rather than localhost TCP: filesystem permissions are the
authentication. The existing ACP bridge binds `127.0.0.1:0` and has to invent a
per-conversation UUID token (`src/agent/bridge.rs:30`) precisely because any
process on the machine can connect to a loopback port. A `0600` socket in a
`0700` directory gets the same guarantee from the kernel with no token to leak
into an environment variable. The bridge's token scheme stays where it is —
it is scoping a conversation, not authenticating a user — but the hardware
socket does not need it.

Why not stdio: several clients at once (the GUI, an MCP server, a CLI
invocation, a second agent), and long-lived jobs that outlive any one client's
process. Stdio is the right shape for the MCP server's own front side (§7.1),
which is a different link.

Why JSON-RPC rather than a bespoke framing: the MCP server speaks JSON-RPC
already, the ACP bridge speaks JSON-RPC already, and server→client progress
needs notifications, which JSON-RPC has. One `serde_json::Value` per line, with
a 1 MiB line cap matching `bridge.rs`'s existing `LIMIT`.

Windows: a named pipe at `\\.\pipe\anode-<sid>` with identical message framing.
Which crate provides it is an open question (§10); `tokio::net::windows::named_pipe`
is the obvious candidate but pulls tokio into `anode-core`, which otherwise
needs only blocking I/O.

### 2.6 Methods on the socket

Requests are JSON-RPC calls; the method set is deliberately small and maps
one-to-one onto what §3–§6 describe.

```
hello                      -> { protocol_version, app_version, host: {...}, capabilities: {...} }
devices.list               -> { devices: [DeviceSnapshot] }
devices.get                -> { device: DeviceSnapshot }
devices.identify           -> job
devices.set_board_override -> { device: DeviceSnapshot }   // §3.2; needs the user
catalog.query              -> { boards: [BoardSummary], total, truncated }
toolchain.status           -> { tools: [ToolReport], required: [...], problems: [...] }
toolchain.install          -> job
firmware.preview           -> { plan, image, warnings, confirmation }
firmware.flash             -> job
project.build              -> job
project.upload             -> job
device.exec                -> job
device.stop                -> { ok }         // soft reset; §5.7
device.fs                  -> job            (list | read | write | remove)
repl.open / send / read / interrupt / soft_reset / close
jobs.list / get / output / cancel
leases.list                -> { leases: [...], caveat }
diagnose                   -> { failure: FailureReport }
policy.get                 -> { mode, devices, allow_unattended, ... }
events.subscribe           -> { subscription_id }
```

Notifications flow server→client: `job.progress`, `job.state`, `device.attached`,
`device.detached`, `device.identified`, `repl.data`, `lease.changed`. A client
receives only the notifications for subscriptions it opened; a subscription is
dropped when its connection closes.

### 2.7 When the desktop app is not running

Everything in §3–§6 works, with three documented gaps, because they are the
things that genuinely require a window:

- **Human confirmation.** `supervised` policy (§9.2) requires a person to
  approve a destructive operation in the GUI. With no GUI there is nobody to
  ask, so the operation is refused with `approval_unavailable` unless the
  caller holds a standing grant (`anode grant`, or `--yes` on the CLI, which
  *is* the human). This is stated rather than silently downgraded.
- **Live editor buffers.** `project.build` and `project.upload` compile what is
  on disk. With a GUI hosting, the service asks it to flush dirty buffers first
  and reports `unsaved_buffers: [...]` in the job result either way, so an
  agent is never surprised by having built a stale file.
- **Bootloader-volume enumeration on Windows**, which `docs/architecture.md`
  already records as unimplemented and which this specification does not fix.

When the desktop app *is* running and also hosting, the agent surface sees the
same `HardwareService` the user's window sees: the same selected port, the same
board overrides, the same lease set, the same `ChipProbe` cache, the same job
list. An agent flashing a board makes the GUI's progress bar move. That is the
whole reason for electing a single host.

---

## 3. Discovery and board intelligence

### 3.1 Listing what is attached

`devices.list` returns one entry per *physical board*, not per device node:
`canonical_ports` has already collapsed `/dev/tty.usbmodem…` and
`/dev/cu.usbmodem…` into the callout path. `profiles::is_likely_hardware_port`
filters out Bluetooth and debug-console pseudo-ports, which are never a board;
`include_all: true` disables that filter for the rare case where it is wrong.

```json
{
  "device_key": "usb:1a86:5B5E106131",
  "generation": 3,
  "port_path": "/dev/cu.usbmodem5B5E1061311",
  "aliases": ["/dev/tty.usbmodem5B5E1061311"],
  "usb": {
    "vendor_id": "1a86",
    "product_id": "55d3",
    "manufacturer": null,
    "serial_number": "5B5E106131",
    "is_uart_bridge": true,
    "is_native_usb": false
  },
  "identification": { "...": "§3.2" },
  "chip": { "...": "§3.3" },
  "runtime": { "...": "§3.4" },
  "capabilities": { "...": "§3.5" },
  "lease": {
    "held": true,
    "holder": {
      "pid": 41122, "process": "anode", "surface": "gui",
      "operation": "REPL session", "job_id": null, "since_unix_ms": 1767142800123
    }
  },
  "first_seen_unix_ms": 1767140000000,
  "last_seen_unix_ms": 1767142903000
}
```

`device_key` is `hardware::device_key` unchanged: `usb:<vid>:<serial>` when the
board reports a serial number, and the `cu`-normalised path otherwise. It is
the identity every other call takes. A board with no serial number cannot be
followed across a renumber; `identification.stability` is `"port_path"` rather
than `"usb_serial"` in that case so an agent knows the key is weaker than it
looks.

### 3.2 Identification

```json
"identification": {
  "board_id": "esp32-s3-generic",
  "name": "ESP32-S3 (generic)",
  "vendor": "Espressif",
  "chip": "esp32s3",
  "generic": true,
  "confidence": "chip_detected",
  "confidence_label": "Chip detected",
  "stability": "usb_serial",
  "evidence": [
    { "source": "usb_shared_descriptor",
      "detail": "1a86:55d3 is a WCH USB-UART bridge; it names no chip",
      "supports": "nothing" },
    { "source": "esptool_probe",
      "detail": "ESP32-S3 (QFN56) revision 0.2",
      "supports": "chip",
      "at_unix_ms": 1767142801000 }
  ],
  "candidates": ["esp32-s3-generic", "xiao-esp32s3", "..."],
  "pinned_by_user": false
}
```

`confidence` is the five-valued ladder, serialised in snake_case; the exact
strings `BoardMatch::confidence()` returns today travel alongside as
`confidence_label` so GUI and API cannot drift. The mapping is
`BoardMatch { board: None } → unidentified`, `from_override → pinned`,
`exact → identified`, `probed → chip_detected`, else `best_guess`.

`evidence[].supports` is the honest part: `"board"` when the source can name a
specific product, `"chip"` when it can name only a family, `"runtime"` for a
REPL banner or a CIRCUITPY volume, `"nothing"` for a shared descriptor that was
examined and found uninformative. An agent that wants to know whether it may
flash reads `supports`, not `name`.

`candidates` is `BoardMatch::candidates` — the boards in the resolved chip's
family — and exists so an agent can offer the user a choice instead of
guessing. Setting one is `devices.set_board_override`, which writes to
`DeviceSettings::board_overrides` keyed by `boards::port_key` and raises
confidence to `pinned`.

**That method is deliberately not an MCP tool in v1.** It is reachable from the
GUI's board picker and from `anode pin`, both of which are a person speaking.
Pinning is the user stating what is physically on their desk; an agent calling
it would be manufacturing the highest confidence level in the ladder from its
own inference, and §9.4 then permits a flash on the strength of it. The
agent-facing move when a board is ambiguous is to present `candidates` and ask,
not to resolve it.

### 3.3 Asking the chip

`devices.identify { device_key, deliberate }` runs `esp::probe`. It is a job,
not a plain read, for three reasons that must be surfaced to the caller:

1. It resets the chip into its ROM bootloader, interrupting whatever was
   running.
2. It needs the port exclusively, so it takes a `LeaseKey::Device` lease and
   will suspend and resume an open REPL session exactly as
   `Workspace::probe_chip_on` does today.
3. It takes seconds — `attempts` of 2 for a speculative look, 7 when the user
   asked, straight out of `workspace_state.rs:793`.

So `devices.identify` is **disruptive but not destructive**: it does not write
flash, but it stops a running program. It is gated at `supervised` level only
when a REPL session or another job is live on that device; otherwise an agent
may call it freely, because not probing is how boards get the wrong firmware.

The result is `esp::ChipReport`, serialised whole:

```json
"chip": {
  "state": "found",
  "chip": "esp32s3",
  "reported_name": "ESP32-S3",
  "revision": "0.2",
  "flash_size": "16MB",
  "psram": { "megabytes": 8, "octal": true },
  "mac": "1c:db:d4:78:54:ec",
  "summary": "ESP32-S3 · rev 0.2 · 16MB flash · 8 MB octal PSRAM",
  "probed_at_unix_ms": 1767142801000
}
```

`state` is `ChipProbe` flattened: `"found" | "running" | "silent" | "failed" |
"not_probed"`, with `message` on `failed`. `"silent"` is the normal, correct
answer for a port fronting an AVR or an STM32, and must not be reported as an
error — `ProbeError::NoAnswer` on a speculative probe means "it is something
else", which `src/esp.rs:241` already says in a comment.

`reported_name` matters: a chip the catalog has no `Chip` variant for (an
ESP32-P4 today) still gets named, and `chip` is `null`. An agent must handle
`reported_name` without `chip`, because the catalog will always trail Espressif
by a part or two.

`mac` is a hardware identifier belonging to the user's device. It is returned
because it is genuinely useful for telling two identical boards apart, but it
is not written into any log the server persists and not included in telemetry
of any kind.

### 3.4 Runtime

Separate from identification, because what a board *can* run and what it *is*
running are different questions and only the second one needs the port.

```json
"runtime": {
  "active": "micropython",
  "source": "repl_banner",
  "detail": "MicroPython 1.24.1",
  "checked_at_unix_ms": 1767142810000,
  "circuitpython_drive": {
    "present": false, "mount_path": null, "board_name": null, "version": null
  },
  "profiles": [
    { "id": "micropython@/dev/cu.usbmodem5B5E1061311", "runtime": "micropython",
      "board_id": "esp32-s3-generic", "label": "MicroPython · ESP32-S3 (generic)",
      "fqbn": null, "is_generic": true, "confidence": "high", "selected": true }
  ]
}
```

`profiles` is `profiles::detect_profiles` verbatim, including its priority
order — a mounted CIRCUITPY drive first, then the identified board's own
runtimes in catalog order, then a generic fallback for each runtime so nothing
is unreachable on an unknown board. `confidence` here is
`profiles::Confidence`, which is a different two-valued thing from
identification confidence and keeps its own name.

`active` comes from `device::probe_runtime` or `device::running_firmware` and
is `null` with `source: "not_checked"` until something asked. Asking costs a
lease and a couple of seconds, so `devices.list` never does it implicitly;
`devices.get { device_key, check_runtime: true }` does.

### 3.5 Capabilities

What this board can be made to do, derived from the catalog and the toolchain,
with no hardware access:

```json
"capabilities": {
  "runtimes": ["micropython", "arduino", "native"],
  "default_runtime": "micropython",
  "flash_method": {
    "kind": "esptool",
    "firmware_extension": ".bin",
    "preparation": "Most boards reset into the bootloader automatically. If the connection fails, hold BOOT while reconnecting.",
    "requires_user_action": false,
    "tool": "esptool"
  },
  "firmware": {
    "micropython": { "variant": "ESP32_GENERIC_S3-SPIRAM_OCT",
                     "page": "ESP32_GENERIC_S3",
                     "availability": "catalog_declared" },
    "circuitpython": { "slug": "espressif_esp32s3_devkitc_1_n8r8",
                       "availability": "catalog_declared" },
    "local_image": { "availability": "always" }
  },
  "toolchain_ids": { "fqbn": "esp32:esp32:esp32s3",
                     "fqbn_source": "catalog",
                     "arduino_core": "esp32:esp32",
                     "pio_board": "esp32-s3-devkitc-1", "idf_target": "esp32s3" },
  "required_tools": [
    { "tool": "python",   "available": true,  "version": "Python 3.12.4" },
    { "tool": "mpremote", "available": true,  "version": "mpremote 1.24.0" },
    { "tool": "esptool",  "available": false, "install_hint": "pip install --user esptool" }
  ],
  "ready": false,
  "blocking": ["esptool is not installed"],
  "note": null
}
```

`fqbn_source` is `"catalog"` or `"user_override"`, from
`Workspace::fqbn_for` and `DeviceSettings::fqbn_overrides`. Arduino cores
rename boards between releases, so the catalog's FQBN is a default a user can
correct; an agent that reports a build failure needs to know which of the two
it used before it suggests editing anything.

`requires_user_action` is `true` for every `FlashMethod::MassStorage`,
`DfuUtil`, `Bossac` and `TeensyLoader` variant: these need a person to hold
BOOTSEL, double-tap RESET, or press the Teensy button. An agent cannot do that,
and the server must not pretend a flash is starting when it is actually waiting
for a human (§5.3).

`availability: "catalog_declared"` is deliberate wording. `BoardDef.mpy_variant`
being `Some` means the catalog claims a build exists under that slug; it does
not mean micropython.org still publishes it. `device::micropython_url` scrapes
the download page at flash time and that is the only moment the claim is
tested. `docs/architecture.md` already records that cores rename boards between
releases. The API must not upgrade a catalog claim into a fact.

Note the MicroPython variant here already reflects the chip report: `esp::micropython_variant`
appends `-SPIRAM_OCT` for a generic ESP32-S3 whose probe found octal PSRAM, and
leaves a named board's maker-specified build alone. So `capabilities.firmware`
changes after a probe, which is correct and is why it is computed per device
rather than per catalog entry.

### 3.6 The catalog as a queryable resource

`catalog.query { query?, chip?, runtime?, vendor?, flash_method?, limit, offset }`
over `BOARD_CATALOG`, using `BoardDef::matches_query` for the free-text field
and `boards_for_chip` / `boards_for_runtime` for the structured ones. Roughly
200 entries; the full dump is about 90 KiB of JSON, which is too much to put in
an agent's context by accident, so `limit` defaults to 25 and the response
carries `total` and `truncated`.

It is also an MCP resource (§7.4) at `anode://catalog`, because an agent that
wants the whole thing once should be able to take it once rather than
paginating a tool.

Per-board detail is everything in `BoardDef` plus the derived fields:
`chip.architecture().label()`, `chip.silicon_vendor()`, `chip.flash_offset()`,
`chip.esptool_name()`, `chip.idf_target()`, `BoardDef::summary()`, and the USB
descriptors with `shared` exposed — because a reader deciding whether a
descriptor identifies a board needs that flag.

---

## 4. Flashing

### 4.1 The two-step shape

A firmware write erases a physical object across the desk. The interface makes
that a two-call operation, always, with no option to skip it:

```
firmware.preview  { device_key, generation, source }  -> FlashPreview + confirmation token
firmware.flash    { device_key, generation, source, confirmation }  -> job
```

`firmware.preview` touches nothing. It builds the `device::FlashRequest` that
`Workspace::flash_request` builds today — board, source, cached `ChipReport`,
`esp::is_native_usb(port)` — and returns what that request resolves to:

```json
{
  "device": { "device_key": "usb:1a86:5B5E106131", "generation": 3,
              "port_path": "/dev/cu.usbmodem5B5E1061311",
              "board_id": "esp32-s3-generic", "confidence": "chip_detected" },
  "image": {
    "source": "micropython",
    "label": "ESP32_GENERIC_S3-SPIRAM_OCT",
    "resolved_from": "chip report: 8 MB octal PSRAM",
    "download_page": "https://micropython.org/download/ESP32_GENERIC_S3/",
    "verified": false
  },
  "plan": {
    "chip": "esp32s3",
    "chip_source": "esptool_probe",
    "offset": "0x0",
    "baud": 460800,
    "baud_reason": "a real UART bridge, so the rate is physical",
    "erase_first": true,
    "detail": ["Chip: ESP32-S3", "Write: erase, then 0x0", "Speed: 460800 baud"]
  },
  "effects": [
    "Erases the entire flash, including any files saved on the board.",
    "Replaces the currently running MicroPython 1.24.1."
  ],
  "warnings": [],
  "preparation": null,
  "confirmation": {
    "token": "cnf_01JQ…",
    "expires_unix_ms": 1767142920000,
    "binds": { "device_key": "...", "generation": 3, "plan_digest": "sha256:…" }
  }
}
```

`plan` is `esp::FlashPlan` and nothing else: `chip.flash_offset()`,
`NATIVE_USB_BAUD` or `BRIDGE_BAUD` from `esp::is_native_usb`, and
`erase_first: true` because a stale filesystem left by the previous firmware is
the usual reason a freshly flashed board will not boot. `plan.detail` is
`FlashPlan::detail()` so the agent-facing confirmation and the GUI's
confirmation dialog are the same three lines.

`chip_source` matters: `FlashRequest::chip()` prefers what the silicon reported
over what the catalog entry assumes, and `tests/flashing.rs:174` pins exactly
that. When `chip_source` is `catalog_default`, the agent is being told that
nobody has asked this board what it is, and the policy (§9.4) may refuse.

`image.verified: false` is permanent for the download paths and is an honesty
flag, not a TODO. `device::download_micropython` fetches over HTTPS and
`esptool` verifies the hash of what it wrote against what it sent — neither
establishes that the bytes micropython.org served are the bytes its maintainers
published, because there is no signature to check. A local image is
`verified: false` too, with `"resolved_from": "local file"` and a SHA-256 of
the file so an agent can at least tell two images apart.

`firmware.flash` requires `confirmation.token`. The token is single-use, bound
to `(device_key, generation, plan_digest)`, and expires after 120 s. If the
board detached and came back in between, `generation` has moved and the token
is rejected with `device_changed` — the specific failure mode where an agent
flashes the next board that happened to take the port. `tests/flashing.rs`
already demonstrates why this matters: the descriptor alone resolves to nothing
and the probe is what makes the write safe, so a write using a stale probe is
not safe.

### 4.2 Progress

The job emits `job.progress` notifications parsed by `esp::progress_from_line`,
which already turns esptool's output into a phase and a percentage and already
returns `None` for lines that should not move the indicator:

```json
{ "method": "job.progress",
  "params": { "job_id": "job_01JQ…",
              "phase": "writing", "percent": 47.0,
              "line": "Writing at 0x0001002f... (47 %)" } }
```

Phases, in order, from `esp::progress_from_line`'s own vocabulary:
`downloading`, `downloaded`, `connecting`, `identifying`, `preparing`,
`erasing`, `writing`, `verified`, `restarting`, then this specification adds
`settling` for §4.3. The human strings stay in `line`; the enum is what an
agent branches on.

For mass-storage, DFU, bossac and Teensy writes there is no percentage —
`device::copy_to_boot_volume` and friends emit progress lines but not
percentages — so `percent` is `null` and the phase set is
`awaiting_volume | writing | restarting`.

### 4.3 Truthful completion

"Firmware written" is the flasher's result. The question asked was whether the
board works now. `device::settle_after_flash` already answers the real one:
it waits up to 20 s for the port node to come back (a chip on its own USB
peripheral re-enumerates and the node genuinely disappears), and for a
MicroPython target it then asks the board over `mpremote` what it is running.

The job result carries both:

```json
{
  "state": "succeeded",
  "write": { "ok": true, "bytes": 1703936, "duration_ms": 24110 },
  "settle": {
    "port_returned": true,
    "running_firmware": "MicroPython 1.24.1",
    "confirmed": true,
    "note": null
  }
}
```

A write that succeeded and a board that did not come back is
`state: "succeeded"` with `settle.port_returned: false` and
`settle.confirmed: false` — **not** a failed job, because the distinction is
real and an agent needs it to decide between "retry the flash" and "tell the
user to press RESET". `settle.note` carries the sentence
`settle_after_flash` already writes for each case, including the one where
`mpremote` is missing so Anode could not confirm the boot at all. An agent that
only reads `state` gets the flasher's truth; one that reads `settle` gets the
user's.

### 4.4 Failure

Every esptool failure goes through `esp::diagnose`, which reads the output tail
into a `FailureKind` and a next step, and never repeats a Python traceback.
That becomes the wire `FailureReport` of §6.3. The taxonomy and its fixes, as
`tests/flashing.rs:209` pins them:

| `failure_kind` | Means | `next` |
| --- | --- | --- |
| `port_busy` | Another program holds the port | Close the serial monitor / REPL |
| `access_denied` | The OS refused the port | Check permissions and serial-device group |
| `no_answer` | Nothing answered the bootloader | Hold BOOT, tap RESET, release BOOT; use a data cable |
| `wrong_chip` | The chip is not what the image is for | Change the board model; both chips are named |
| `disconnected` | The port went away mid-write | Reconnect over USB |
| `link_unstable` | Packets dropped | Shorter cable, direct port, not a hub |
| `unknown` | Something else esptool said | The last non-empty output line, verbatim, no invented advice |

`esp::FlashPlan::slowed()` exists for one retry at 115 200 baud after a
`link_unstable` failure. The service performs that retry automatically **once**,
within the same job, and records it in the job's event stream as
`retry: { reason: "link_unstable", baud: 115200 }`. It does not retry anything
else, because a `no_answer` is a button that was not pressed and retrying it
just wastes 30 seconds.

### 4.5 Building and uploading a project

Flashing replaces the runtime; building and uploading put the user's program on
top of it. Both dispatch on `Runtime` exactly as `Workspace::build_project` and
`Workspace::upload_project` do:

| Runtime | `project.build` | `project.upload` | Needs a lease |
| --- | --- | --- | --- |
| MicroPython | nothing to build; returns `not_applicable` | `device::upload_code` per device source file (`mpremote fs cp`) | yes |
| CircuitPython | `not_applicable` | `device::circuitpython_deploy` — a file copy onto the CIRCUITPY volume | volume lease only |
| Arduino | `device::arduino_compile` (needs `fqbn`) | `device::arduino_upload` | yes |
| Native | `device::platformio_build` or `device::idf_build` by project kind | `device::platformio_upload` or `device::idf_flash` | yes |

`project.build` takes no device lease — compilation uses saved files and must
not take the port, which is why `Workspace::spawn_build_work` passes
`uses_port: false`. An agent can therefore build while a REPL session is open,
which is the common inner loop.

Preconditions are reported as structured refusals rather than log lines:
`fqbn_missing` when `Workspace::require_fqbn` would fail (the board has no
Arduino board name and `docs/architecture.md` records that cores rename
boards), `idf_target_missing` for a non-Espressif board asked to use ESP-IDF,
and `tool_missing` carrying `Tool::install_hint()`. For `Runtime::Native` a
missing tool is only fatal when *both* PlatformIO and ESP-IDF are missing,
mirroring `Workspace::first_missing_tool`.

`project.upload` is destructive in the ordinary sense — it overwrites `main.py`
or replaces the running sketch — but not in the brick-the-board sense. It sits
at `supervised` gating with a cheaper confirmation: a `confirmation` token is
required only when the policy mode is `supervised` and the target file already
exists on the device.

---

## 5. Running and debugging code

### 5.1 Jobs

Anything that can take more than about two seconds is a job. A job has an id,
a kind, a state, an append-only event log with a cursor, and an owner lease.

```rust
pub enum JobState {
    Queued,
    BlockedOnConfirmation,   // waiting for a confirmation token (§4.1)
    WaitingForLease,         // another holder has the device
    WaitingForUser,          // hold BOOTSEL / press the Teensy button (§5.3)
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

pub enum JobKind {
    Identify, Flash, Build, Upload, Exec, DeviceFs, ToolInstall,
}
```

```
      submit
        │
        ▼
     Queued ──────────────► Cancelled
        │                        ▲
        ├─► BlockedOnConfirmation┤   (token missing or expired)
        ├─► WaitingForLease ─────┤   (lease taken, or timeout)
        ├─► WaitingForUser ──────┤   (volume never appeared, or timeout)
        ▼
     Running ───────────────► Failed   (FailureReport attached)
        │
        └──────────────────► Succeeded (result attached; see §4.3)
```

`jobs.output { job_id, cursor, limit }` returns events after a cursor, which is
the only read shape that works for an MCP client that cannot hold a stream.
The event log is bounded: 2 000 lines per job, with the head preserved and the
middle elided (`elided: N` in the response), because the first lines of a
failure are where the cause is and the last lines are where the error is, and
the middle of a 40 000-line PlatformIO build is neither.

Jobs are retained for 30 minutes after they terminate, or 50 jobs, whichever
comes first, so that `diagnose` (§6.3) can still see a failure the agent is
asking about.

Cancellation: `jobs.cancel` sets a flag the job's worker checks between
process spawns, and kills the child process group for a running subprocess
(`src/agent/jobs.rs` already does the `terminate_group` work for terminal
jobs). **A flash in the `writing` phase is not cancellable** — stopping
`esptool` mid-write leaves the board with a partial image, which is worse than
letting it finish. `jobs.cancel` on such a job returns
`cancel_refused: "a write in progress cannot be interrupted safely"` and the
job continues. This is a deliberate asymmetry and it needs to be in the tool
description so an agent does not treat cancel as universally available.

### 5.2 Executing code

`device.exec { device_key, generation, code, timeout_ms, output_limit }` runs
`device::run_code`, which writes the code to a temporary file and invokes
`mpremote run`. Output is captured, bounded by `output_limit` (default 32 KiB,
matching `agent::tools::OUTPUT_LIMIT`) and truncated from the tail with
`truncated: true` — the tail, because a traceback is at the end.

`timeout_ms` defaults to 30 000 and caps at 300 000. On timeout the child is
killed, a soft reset is sent (`device::stop_code`), and the job fails with
`failure_kind: "timeout"` and whatever output arrived.

Two things the interface must say out loud. First, `device.exec` runs arbitrary
code on a device that may be connected to actuators; it is gated at the same
level as a flash in `supervised` mode even though it erases nothing, because a
motor driver does not care that the flash was untouched. Second, it requires
MicroPython or CircuitPython — `Runtime::is_interpreted()` — and returns
`unsupported_operation` for an Arduino or native board, where the equivalent is
`project.build` plus `project.upload`.

### 5.3 Operations that need a human

A `FlashMethod::MassStorage` board has to be in its bootloader before anything
can be written, and only a person can hold BOOTSEL. The job therefore enters
`WaitingForUser` and emits:

```json
{ "method": "job.state",
  "params": { "job_id": "job_…", "state": "waiting_for_user",
              "action_required": {
                "kind": "enter_bootloader",
                "instruction": "Hold BOOTSEL while connecting the board, so its boot volume mounts.",
                "expires_unix_ms": 1767143000000,
                "waiting_for": "a mounted volume containing INFO_UF2.TXT named RPI-RP2" } } }
```

The instruction is `FlashMethod::preparation()`, which already has the right
sentence for each variant. The service polls `device::boot_volumes` for up to
60 s. If more than one matching volume is mounted it fails with
`ambiguous_volume` rather than picking one, because two boards in bootloader
mode and one guess is how the wrong board gets flashed —
`docs/architecture.md` already states this rule for the GUI and it does not
relax for an agent.

An agent cannot satisfy `action_required`; it has to relay the instruction to
the user and wait. That is the correct outcome and the tool description says
so, so a model does not retry in a loop.

### 5.4 The REPL as something an agent can drive

The REPL is stateful and interactive, which does not fit a request/response
tool. So it is a session with an explicit lifecycle, and reads are by cursor
against a server-side ring buffer.

```
repl.open   { device_key, generation }        -> { session_id, cursor }
repl.send   { session_id, data }              -> { cursor }
repl.read   { session_id, cursor, limit_bytes, wait_ms } -> { data, cursor, state }
repl.interrupt   { session_id }               -> ok        // Ctrl-C ×2
repl.soft_reset  { session_id }               -> ok        // Ctrl-D
repl.close  { session_id }                    -> ok
```

`repl.open` calls `ReplConnection::open_exclusive` with a `LeaseKey::Device`
lease, so the session holds the port for its lifetime and the lease's
`operation` field says so — which is how a later `port_busy` names the REPL as
the holder. The existing open sequence is kept: `\x03\x03\x02` on connect to
interrupt whatever is running and reprint the banner, because opening the port
resets an ESP32-S3 and re-runs a blocking `main.py`. The boot-loop spam filter
("invalid header: 0x…") stays too.

The ring buffer is 256 KiB per session. `repl.read` with `wait_ms > 0` is a
long poll: it returns as soon as any new bytes arrive, or after `wait_ms`
(capped at 10 000) with whatever is there. This is the only concession to
streaming in the whole surface and it exists because polling a REPL at a fixed
interval either burns tool calls or misses output.

`state` is `"open" | "disconnected" | "error"`, from `ReplEvent::Disconnected`
and `ReplEvent::Error`. A session whose device detaches goes to `disconnected`
and its lease is released; `repl.send` to it returns `device_changed`.

Sessions are owned by the connection that opened them and are closed when that
connection drops, with a 60 s grace so an MCP server that reconnects does not
lose a session. Idle sessions (no read, no send) close after 15 minutes.

`repl.send` sends bytes, not lines. The agent is responsible for the trailing
`\r`. Paste mode (`\x05` … `\x04`) is available by sending the control
characters; the server does not wrap code for the agent, because guessing
whether a block needs paste mode is exactly the kind of helpfulness that
produces a half-executed function.

### 5.5 Reading serial output without taking the port

An agent that wants to watch a board print does not necessarily want to hold
the port. There is no way around this: a serial device has one reader. So
there is no passive tap, and the interface says so rather than offering a
`serial_tail` that silently opens the port.

What exists instead:

- `repl.read` for a session the caller opened.
- `jobs.output` for the output of a job the caller ran, which covers "run this
  and show me what it printed".
- The host's own device log — `anode://log/device`, the `LogEntry` stream
  `Workspace::add_log` already maintains, with `LogKind` and timestamps — as a
  read-only resource. It carries what the GUI's Output panel shows, including
  operations the user performed in the window, which is often exactly the
  context an agent is missing.

### 5.6 The device filesystem

One tool, four actions, because four tools that each wrap one `mpremote fs`
subcommand is the kind of granularity that fills a context window with schemas.

```
device.fs { device_key, generation, action: "list"|"read"|"write"|"remove", path, content? }
```

Backed by `device::device_fs_ls`, `device_fs_cat`, `device_fs_put`,
`device_fs_rm`. Each takes a device lease for the duration of the call, which
is short.

`list` returns `DeviceFileEntry` with one correction: `mpremote fs ls` does not
report sizes and `device_fs_ls` currently hardcodes `size: 0`. The wire format
emits `"size": null`, not `0`, because a zero-byte `main.py` and an unknown
size are different facts and an agent will act on the difference.

`write` takes UTF-8 `content` capped at 256 KiB, writes it to a temp file and
`mpremote fs cp`s it. Binary writes are not supported in v1 (open question,
§10). `remove` is destructive in the plain sense and requires confirmation
under `supervised` policy; it is not recursive and returns
`unsupported_operation` for a directory, because `mpremote fs rm` is not
recursive either and emulating it with a tree walk is a good way to erase a
board's filesystem on a path typo.

### 5.7 Stopping a running program

`device.stop { device_key }` → `device::stop_code`, which is
`mpremote soft-reset`. It is its own call rather than a mode of `exec`, because
"the board is stuck in a loop" is the state an agent is in when it needs this
and it should not have to construct an exec request to get out of it. It takes
the lease, so a stop while a flash is writing returns `port_busy` naming the
flash job — which is the right answer.

---

## 6. Troubleshooting and diagnostics

This section is the one that decides whether an agent is useful at 11pm when
the board does not work. Everything here is read-only and cheap.

### 6.1 Toolchain

`toolchain.status { board_id?, runtime? }` runs `toolchain::probe_all` over
`Tool::ALL`, or `toolchain::required_tools(board, runtime)` when a board and
runtime are given.

```json
{
  "tools": [
    { "tool": "esptool", "available": true,
      "location": { "kind": "python_module", "module": "esptool" },
      "version": "esptool v5.2.0",
      "esptool_syntax": "hyphen",
      "purpose": "Flash Espressif firmware over serial" },
    { "tool": "mpremote", "available": false,
      "location": { "kind": "missing" },
      "install_hint": "pip install --user mpremote",
      "installable": true,
      "docs_url": "https://docs.micropython.org/en/latest/reference/mpremote.html" }
  ],
  "required_for": { "board_id": "esp32-s3-generic", "runtime": "micropython",
                    "tools": ["python", "mpremote", "esptool"] },
  "ready": false,
  "problems": [
    { "code": "tool_missing", "tool": "mpremote",
      "effect": "Cannot upload code, read the device filesystem, or confirm that a flash booted",
      "fix": "pip install --user mpremote" }
  ],
  "search_path": {
    "inherited_path_entries": 14,
    "extra_dirs_searched": ["/opt/homebrew/bin", "/usr/local/bin", "~/.local/bin"],
    "note": "A GUI process launched from the Dock inherits a minimal PATH; these directories are searched as well."
  }
}
```

`location` is `toolchain::Location`, which distinguishes an executable on PATH
from a Python module reached as `python3 -m esptool`. That distinction is not
cosmetic: an agent told to "install esptool" when it is already reachable as a
module will run a pip command that does nothing.

`esptool_syntax` exposes `esp::syntax()` — whether the installed esptool is the
v4 `write_flash` or the v5 `write-flash` vocabulary. An agent reading a user's
pasted esptool command line needs this to know which spelling to expect.

`toolchain.install { tool }` is a job wrapping `toolchain::install`. It is
restricted to the two routes that module already allows — pip for the Python
tools, Homebrew for the native ones, both naming an exact package — and refuses
anything else with the command for the user to run. It is destructive in the
"changes the machine" sense and gated accordingly (§9).

### 6.2 Who has the port

`devices.list` already carries `lease`, but the dedicated question deserves a
dedicated answer because an agent debugging `port_busy` should not have to
diff two device listings:

```json
// leases.list
{ "leases": [
    { "key": { "kind": "device", "value": "usb:1a86:5B5E106131" },
      "holder": { "pid": 41122, "process": "anode", "surface": "gui",
                  "operation": "REPL session", "job_id": null,
                  "since_unix_ms": 1767142800123 },
      "age_ms": 102877 } ],
  "caveat": "A process that does not take an Anode lease — a terminal running screen or mpremote — holds the port without appearing here." }
```

The caveat ships in the response, every time, because it is the difference
between a correct diagnosis and a confident wrong one.

### 6.3 Why did this fail

`diagnose { job_id }` or `diagnose { text, context: { device_key?, runtime? } }`
produces one `FailureReport`. This is the capability the whole troubleshooting
section exists for, and it is built by unifying two classifiers that currently
live apart:

- `esp::diagnose(tail, expected_chip) -> esp::Diagnosis { kind, what, next }`,
  which reads esptool output.
- `recovery::RecoveryKind::from_error(error)` plus
  `RecoveryContext::steps(kind)`, which reads any error string and produces an
  ordered checklist specific to the runtime.

They overlap (`PortBusy`/`PortBusy`, `Disconnected`/`Disconnected`,
`Denied`/`AccessDenied`, `NoAnswer`/`Bootloader`) without agreeing, which is
tolerable inside one GUI and is not tolerable on a wire format. `anode-core/src/diagnosis.rs`
defines the single taxonomy and both existing classifiers feed it:

```rust
pub enum FailureKind {
    PortBusy, AccessDenied, Disconnected,
    NoAnswer,            // esp::NoAnswer + recovery::Bootloader
    WrongChip, LinkUnstable,
    RawReplFailed,       // recovery::RawRepl
    VolumeMissing,       // recovery::DriveMissing
    AmbiguousVolume,
    ToolMissing, BuildFailed, Timeout, Unknown,
}

pub struct FailureReport {
    pub kind: FailureKind,
    pub what: String,            // one sentence, no traceback
    pub next: Option<String>,    // the single most likely fix
    pub steps: Vec<String>,      // RecoveryContext::steps, ordered
    pub firmware_help: Option<String>,
    pub documentation: Option<&'static str>,
    pub evidence: Vec<String>,   // the output lines the classification rests on
    pub confident: bool,
}
```

`confident` is false when the classifier fell through to `FailureKind::Unknown`
and `what` is just the last non-empty output line. `src/esp.rs:546` already
takes that branch rather than inventing advice, and the wire format keeps the
distinction so an agent does not present a guess as a diagnosis.

`steps` comes from `RecoveryContext::steps`, which varies by runtime: the
MicroPython checklist talks about the `>>>` prompt and Ctrl-C, the Arduino one
explicitly says a sketch does not provide a Python prompt. That runtime-specific
phrasing is a large part of why the guidance is good, so `diagnose` requires a
runtime in its context, falling back to the device's active profile.

`firmware_help` is `RecoveryContext::firmware_help`, which refuses to give a
bootloader sequence for a generic or unidentified board and says to identify
the board first. An agent must not work around that by reading
`capabilities.flash_method.preparation` and presenting it as the answer; the
tool description says so, and §9.4 makes the corresponding flash refuse anyway.

`diagnose` never touches hardware. It is pure text analysis over a job's
captured output, which means an agent can call it freely and a test can call it
with a fixture.

### 6.4 Board health

There is no `board_health` call, because there is no honest way to implement
one. What a caller can do is compose: `devices.get { check_runtime: true }`
answers "is something running and what", `devices.identify` answers "what chip
is this", `device.exec` with a two-line script answers "does it respond", and
`toolchain.status` answers "can I do anything about it". A single `health:
"good"` field would be the API flattening exactly the uncertainty this
interface exists to preserve.

---

## 7. The MCP surface

### 7.1 Shape

`anode mcp` is a stdio MCP server. It speaks MCP on stdin/stdout to the agent
host and the socket protocol (§2.5) to the hardware host. It holds no hardware
state of its own; it is a translator, in the same way `src/agent/bridge.rs`'s
relay is a translator today. If the socket is absent it auto-starts a host
(§2.2); if the host goes away mid-session every tool returns
`host_unavailable` with the command to start one, rather than silently
returning empty device lists.

A `--socket PATH` flag and an `ANODE_SOCKET` environment variable override
discovery, which is what the test harness uses.

Registration in a host is the usual stanza:

```json
{ "mcpServers": { "anode": { "command": "anode", "args": ["mcp"] } } }
```

The in-app ACP bridge keeps its own per-conversation endpoint and its workspace
tools, which see live editor buffers and a specific conversation's approval
state and have no equivalent here. Three names collide with tools the bridge
already ships in `src/agent/tools.rs`, and each resolves the same way — the
implementation converges on the service described in this document, and the
bridge's name is kept or retired on the basis of which is clearer:

| Bridge tool today | Becomes |
| --- | --- |
| `anode_board_status` | retired; `anode_devices` replaces it |
| `anode_job_status` + `anode_job_cancel` | retired; `anode_job` with an `action` replaces both |
| `anode_build` | kept, backed by `project.build` |

The bridge's `anode_terminal_exec` stays where it is and is not mirrored here
(§9.4, item 4).

### 7.2 Tools

Twelve. The granularity rule is that a tool exists when an agent would reach
for it as a distinct intent, and actions collapse into one tool when they share
a target and a mental model (the device filesystem, a job's lifecycle).

| Tool | Class | Confirmation | Backed by |
| --- | --- | --- | --- |
| `anode_devices` | read | no | `devices.list` / `devices.get` |
| `anode_catalog` | read | no | `catalog.query` |
| `anode_toolchain` | read / install | install only | `toolchain.status` / `toolchain.install` |
| `anode_diagnose` | read | no | `diagnose` |
| `anode_job` | read / cancel | no | `jobs.get` / `jobs.output` / `jobs.cancel` |
| `anode_device_identify` | disruptive | when the device is in use | `devices.identify` |
| `anode_build` | safe mutate (host fs) | no | `project.build` |
| `anode_device_fs` | mutate device | write/remove | `device.fs` |
| `anode_upload` | mutate device | overwrite only | `project.upload` |
| `anode_exec` | execute | yes under `supervised` | `device.exec` / `device.stop` |
| `anode_repl` | execute, stateful | on open under `supervised` | `repl.*` |
| `anode_flash` | **destructive** | **always, two-step** | `firmware.preview` / `firmware.flash` |

Read-only tools: `anode_devices`, `anode_catalog`, `anode_diagnose`,
`anode_job` (except `action: "cancel"`), and `anode_toolchain` with
`action: "status"`. Everything else touches the machine or the board.

Tool inputs, abbreviated to the fields that are not obvious:

```jsonc
// anode_devices
{ "device_key": "…",        // optional; omitted lists everything
  "check_runtime": false,   // takes a lease and a few seconds when true
  "include_all": false }    // include ports that do not look like hardware

// anode_catalog
{ "query": "esp32s3", "chip": "esp32s3", "runtime": "micropython",
  "vendor": "Seeed Studio", "board_id": "xiao-esp32s3",
  "limit": 25, "offset": 0 }

// anode_device_identify
{ "device_key": "…", "generation": 3, "deliberate": true, "wait_ms": 20000 }

// anode_flash
{ "device_key": "…", "generation": 3,
  "source": { "kind": "micropython" | "circuitpython" | "local_image",
              "path": "/abs/path.bin" },     // local_image only
  "confirmation": "cnf_01JQ…",               // omit for the preview step
  "wait_ms": 0 }

// anode_exec
{ "device_key": "…", "generation": 3,
  "action": "run" | "stop",
  "code": "import machine; print(machine.freq())",
  "timeout_ms": 30000, "output_limit": 32768 }

// anode_repl
{ "action": "open"|"send"|"read"|"interrupt"|"soft_reset"|"close",
  "session_id": "…", "device_key": "…", "generation": 3,
  "data": "print(1)\r", "cursor": 4096, "wait_ms": 2000, "limit_bytes": 16384 }

// anode_device_fs
{ "device_key": "…", "generation": 3,
  "action": "list"|"read"|"write"|"remove",
  "path": ":/main.py", "content": "…", "confirmation": "cnf_…" }

// anode_job
{ "action": "get"|"output"|"cancel", "job_id": "job_…",
  "cursor": 0, "limit": 8192 }

// anode_diagnose
{ "job_id": "job_…" }   // or { "text": "…", "device_key": "…", "runtime": "micropython" }
```

Every result is the envelope of §9.1. Every tool that targets a device accepts
`generation` and fails `device_changed` when it has moved — optional on reads,
**required** on `anode_flash`, `anode_exec`, `anode_upload` and
`anode_device_fs` with a mutating action.

### 7.3 Long-running operations over a request/response protocol

A flash takes between twenty seconds and two minutes. MCP tool calls are
request/response and an agent host will time one out. So:

**Every tool that can exceed a few seconds returns a job handle immediately.**

```json
{ "status": "running",
  "data": { "job_id": "job_01JQ…", "kind": "flash", "state": "running",
            "phase": "erasing", "percent": null,
            "poll": { "tool": "anode_job", "arguments": { "action": "get", "job_id": "job_01JQ…" } },
            "expected_duration_ms": 45000 } }
```

`poll` names the exact next call, because an agent that has to infer the
polling contract from a description gets it wrong often enough to matter.

Three refinements on top of that base:

1. **`wait_ms`.** Any job-returning tool accepts `wait_ms` (0–60 000, default
   0). The server waits up to that long for the job to terminate before
   replying. A 4-second chip probe with `wait_ms: 20000` is one round trip; a
   two-minute flash with the same value returns a running handle after 20 s.
   This keeps the common fast cases from costing two calls without pretending
   slow ones can be synchronous.
2. **MCP progress notifications.** When the client supplies a `progressToken`
   in `_meta`, the server emits `notifications/progress` carrying
   `{ progress, total, message }` from the job's phase and percentage. This is
   advisory: the job remains pollable and nothing in the protocol depends on
   the client supporting it.
3. **Cancellation.** `notifications/cancelled` for an in-flight tool call maps
   to `jobs.cancel`, with the §5.1 exception that a write in progress refuses.

A job outlives the MCP call that created it and outlives the MCP server
process. An agent whose host restarts mid-flash reconnects, calls
`anode_devices`, sees the lease held by `job_01JQ…`, and polls it. That is only
possible because the job lives in the host (§2.2).

### 7.4 Resources

Resources are for things an agent should be able to take once and read, rather
than call repeatedly.

| URI | Content | Changes |
| --- | --- | --- |
| `anode://catalog` | The full board catalog as JSON | Only on upgrade |
| `anode://catalog/{board_id}` | One board, fully expanded | Only on upgrade |
| `anode://devices` | The current `devices.list` snapshot | `listChanged` on attach/detach |
| `anode://device/{device_key}` | One device, full detail | On re-identification |
| `anode://job/{job_id}/log` | A job's full captured output as text | While running |
| `anode://log/device` | The host's device log (§5.5) | Continuously |
| `anode://toolchain` | `toolchain.status` with no board filter | On install |

`anode://catalog` is ~90 KiB. It is offered as a resource precisely so a host
can decide whether to inline it, instead of an agent paginating it through a
tool into its own context.

### 7.5 Prompts

Three, because they encode workflows that are easy to get wrong and the
sequence matters more than any individual call:

- **`identify-this-board`** — list devices; for anything below `identified`
  confidence whose descriptor is a bridge or native Espressif USB, probe it;
  report the confidence ladder honestly, including what remains unknown; offer
  `candidates` for the user to pin rather than picking one.
- **`flash-micropython`** — identify first, preview, present the plan and the
  erase warning in the user's own terms, obtain the user's agreement, flash,
  and report `settle` rather than `write` as the outcome.
- **`why-wont-my-board-work`** — `toolchain.status`, then `leases.list` with
  its caveat, then the last failing job through `diagnose`, then the
  runtime-specific `steps`; never a bootloader sequence for a board below
  `identified` confidence.

---

## 8. The CLI

### 8.1 Why it exists on its own

The CLI is not a demo of the server. It is the only way to use Anode on a
headless Raspberry Pi with boards attached, the thing a CI job runs to flash a
test fixture before an integration suite, and the fallback for a developer who
does not want a window open. `anode-core` not depending on `gpui-kit` (§2.1) is
what makes that true, and it should be enforced by a build in CI that compiles
the CLI on a machine with no display.

### 8.2 Commands

```
anode serve [--socket PATH] [--idle-timeout SECS] [--daemonize] [--foreground]
anode mcp   [--socket PATH]
anode status                                   # host, socket, version, policy mode

anode devices [--all] [--check-runtime] [--json]
anode identify <device> [--deliberate] [--json]
anode pin <device> <board-id>                  # the user says what this board is
anode catalog [QUERY] [--chip C] [--runtime R] [--vendor V] [--json]
anode doctor [--board ID] [--runtime R] [--json]

anode flash <device> (--micropython | --circuitpython | --image PATH) [--yes] [--json]
anode build [--project DIR] [--json]
anode upload <device> [--project DIR] [--yes] [--json]

anode run <device> [FILE | -c CODE] [--timeout SECS] [--json]
anode stop <device>
anode repl <device>                            # interactive; not --json
anode fs <device> (ls PATH | get PATH | put LOCAL REMOTE | rm PATH) [--yes] [--json]

anode jobs [--json]
anode logs <job-id> [--follow] [--json]
anode explain (<job-id> | --text -) [--json]
anode leases [--json]
anode grant <device> [--for DURATION] [--operations flash,exec]   # §9.2
```

`<device>` accepts a `device_key`, a port path, or a unique prefix of either.
With exactly one board attached it may be omitted entirely; with more than one
it is required and the error lists them, because guessing which board to flash
is the single worst thing this tool could do.

### 8.3 Output

Human output by default, on stdout, written for a terminal: a device table with
the confidence as a visible column, a flash as a progress line that rewrites
itself, a failure as `what` then `next` then the numbered `steps`. Colour when
stdout is a TTY and `NO_COLOR` is unset.

`--json` emits exactly one JSON document on stdout — the §9.1 envelope — and
nothing else; progress goes to stderr as ndjson so a script can `tee` it or
discard it. A command that produces a job and is not given `--wait` prints the
job id and exits 0 with `state: "running"`; `--wait` (the default for `flash`,
`build`, `upload`, `run`) blocks and exits on the terminal state.

`anode repl` is an interactive terminal session and has no `--json`. It
connects, forwards the terminal, and handles Ctrl-C as the board's interrupt
rather than its own exit, which is `Ctrl-]` — stated in a one-line banner,
because a REPL you cannot leave is a bug report.

### 8.4 Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. For `flash`, the write succeeded **and** the board came back. |
| 1 | Generic failure |
| 2 | Usage error (bad arguments, ambiguous device) |
| 3 | No matching device |
| 4 | Port busy — another holder; `leases` says who |
| 5 | A required tool is missing |
| 6 | The board did not answer (`no_answer`, `raw_repl_failed`, `device_silent`) |
| 7 | The write succeeded but the board did not come back or did not confirm |
| 8 | Timed out or cancelled |
| 9 | Refused by policy, or confirmation required and `--yes` absent |
| 10 | No host and one could not be started |

Code 7 is the one that earns its place: a CI job that flashes a fixture needs
to distinguish "esptool failed" from "esptool succeeded and the board is now a
brick", and a single non-zero code would make those the same event.

---

## 9. Safety

### 9.1 The envelope

Every response, on every surface, is one of two shapes. The success shape
extends the envelope `src/agent/tools.rs` already produces, so the ACP bridge
and this interface agree:

```json
{ "status": "ok",     "data": { }, "warnings": [ ] }
{ "status": "running","data": { "job_id": "…", "...": "…" } }
{ "status": "error",
  "error": {
    "code": "port_busy",
    "message": "The serial port is open in another program.",
    "next": "Close any serial monitor, REPL or terminal using this board, then flash again.",
    "retryable": true,
    "details": { "holder": { "pid": 41122, "process": "anode", "surface": "gui" } }
  } }
```

`code` is from a closed set: `no_such_device`, `device_changed`, `port_busy`,
`access_denied`, `tool_missing`, `board_unknown`, `unsupported_operation`,
`confirmation_required`, `confirmation_invalid`, `approval_unavailable`,
`policy_refused`, `permission_denied`, `invalid_argument`, `path_escape`,
`job_not_found`, `cancel_refused`, `timeout`, `cancelled`, `device_silent`,
`ambiguous_volume`, `firmware_unavailable`, `host_unavailable`,
`host_already_running`, `protocol_mismatch`, `internal`.

`code` names what the *request* hit; `FailureKind` (§6.3) names what the
*hardware* did. They are different vocabularies on purpose: a flash that fails
because the bootloader was silent is `code: "device_silent"` carrying
`details.failure: FailureReport { kind: "no_answer", … }`.

Adding a code is a protocol change; a client must treat an unrecognised code as
`internal` and surface the message rather than crashing.

### 9.2 Authorization

Authority comes from the user, through the GUI or through the CLI, and never
from anything the server read. A policy file at
`$ANODE_CONFIG_DIR/anode/agent-policy.json`:

```json
{
  "version": 1,
  "mode": "supervised",
  "devices": {
    "usb:1a86:5B5E106131": { "label": "bench S3",
                             "operations": ["identify", "exec", "repl", "upload", "flash"],
                             "expires_unix_ms": 1767229200000 }
  },
  "allow_unattended": false,
  "allow_tool_install": false
}
```

Three modes:

- **`read_only`** — discovery, catalog, toolchain status, diagnose, job reads.
  Nothing takes a lease except `devices.identify`, which is refused too. This
  is the default on a fresh install, because the first time an agent touches
  this interface the user has not yet decided anything.
- **`supervised`** (the recommended mode) — reads are free; everything that
  takes a lease or changes the board requires a human approval for that
  operation on that device. With the GUI hosting, that is a dialog carrying
  `plan.detail` and `effects`, the same dialog `src/panels/flash.rs` already
  shows. Without a GUI, it is `--yes` on the CLI, which *is* the human. An
  approval covers one operation on one device at one generation; it is not a
  standing grant.
- **`autonomous`** — a per-device, time-boxed, operation-scoped grant recorded
  in `devices`, created only by `anode grant` or an explicit GUI toggle.
  Operations within the grant proceed without a prompt. Grants expire; the
  default is 8 hours and there is no "forever".

An agent cannot change the policy. `policy.get` exists; `policy.set` does not
exist on the socket at all, so there is nothing for a confused model or a
prompt injection to call.

### 9.3 Destructive-operation gating

`anode_flash` cannot be reached in one call under any mode. The two-step
confirmation of §4.1 is structural, not a policy setting: `firmware.flash`
without a valid token returns `confirmation_required` even in `autonomous`
mode, where the grant covers *the human prompt*, not *the token*. The token
binds `(device_key, generation, plan_digest)` so that:

- a board swapped between preview and flash is caught (`device_changed`);
- a board re-probed between preview and flash, producing a different chip and
  therefore a different offset or variant, is caught (`plan_digest` moved);
- a token for one board cannot flash another;
- a replayed token cannot flash twice.

`anode_device_fs` with `remove`, `anode_upload` over an existing file, and
`toolchain.install` use the same token mechanism with a shorter binding.

### 9.4 What the server refuses

Flatly, in every mode, regardless of what any caller asks:

1. **An esptool write to a device whose identification is below
   `chip_detected`.** If nobody has asked the chip what it is, the offset and
   the image are a guess derived from a bridge descriptor, and
   `tests/flashing.rs:113` exists because that guess is wrong often enough to
   matter. The refusal carries `next: "run anode_device_identify first"`.
   A `pinned` board is exempt — it is the user's decision.
2. **A bootloader-volume write when more than one matching volume is mounted**
   (`ambiguous_volume`).
3. **Any eFuse operation.** `espefuse` burns one-way bits and can permanently
   disable JTAG, enable secure boot, or brick a chip. It is not exposed, not
   reachable through any parameter, and not planned.
4. **An arbitrary command line.** No tool on this surface takes an argv. The
   service constructs every subprocess from a named operation plus validated
   parameters. The in-app ACP bridge's `anode_terminal_exec` exists and is a
   deliberate, separately-approved escape hatch; the hardware surface does not
   get one.
5. **A path outside the project root** for `project.*`, via
   `agent::tools::scoped_path` / `scoped_write_path`, which already reject
   traversal and symlink escapes and are tested for it. A local firmware image
   is the one path that may be absolute, and it must be an existing regular
   file the user's process can read.
6. **Cancelling a write in progress** (§5.1).
7. **Changing its own policy**, or writing anything into the policy file.

### 9.5 What this is not

This is a guardrail against accident, not a sandbox. An agent with shell access
can run `esptool write_flash` directly and nothing here stops it. The existing
engineering-tools document already says this and it is restated because it is
the kind of claim that quietly inflates: *Anode's checks do not constrain an
agent whose execution environment is unconstrained.* What they do is make the
safe path the easy path, make the destructive path visible and two-step, and
make the resulting state inspectable.

Serial output, `boot_out.txt`, a firmware filename and a datasheet an agent
read are all input data. None of them can grant a permission, raise a
confidence level, or supply a confirmation token.

---

## 10. Versioning, errors and testing

### 10.1 Protocol versioning

`hello` returns `protocol_version`, an integer, starting at 1, independent of
the application version. Adding a method, a field, an enum variant in an
open-ended field, or an error code is additive and does not bump it. Removing a
field, changing a field's meaning or type, or narrowing an enum bumps it.

A client sends its own `protocol_version` in `hello`; a host that cannot serve
it responds `protocol_mismatch` with the range it supports, and the client
tells the user to upgrade rather than guessing. A host serves exactly one
version in v1; a compatibility window is an open question.

`capabilities` in `hello` lets a client degrade without version checks:

```json
{ "protocol_version": 1, "app_version": "0.1.0",
  "host": { "pid": 41122, "surface": "gui", "since_unix_ms": 1767140000000 },
  "capabilities": { "flash": true, "repl": true, "device_fs": true,
                    "boot_volumes": true, "tool_install": true,
                    "live_buffers": true } }
```

`boot_volumes: false` on Windows and `live_buffers: false` when a headless
daemon is hosting are the two that matter today.

The MCP server advertises its own version in `serverInfo` and pins the MCP
protocol version it implements, exactly as `src/agent/bridge.rs:167` does now.

### 10.2 Testing with no hardware attached

The codebase already has the right pattern and it generalises. `tests/flashing.rs`
is built around one real ESP32-S3: its actual USB descriptor, the actual text
`esptool flash-id` printed, and the actual micropython.org page layout. A change
that breaks the chain from "plugged in" to "the right image at the right
offset" fails there with nothing connected. That is the model for all of it.

**Layer 1 — pure, fixture-driven.** Captured real output under
`tests/fixtures/`, one directory per tool and version:

```
tests/fixtures/
  esptool/v5.2.0/flash-id-esp32s3.txt      # already inline in tests/flashing.rs
  esptool/v5.2.0/write-flash-success.txt
  esptool/v4.7.0/write_flash-port-busy.txt
  esptool/v5.2.0/wrong-chip.txt
  mpremote/fs-ls-micropython.txt
  mpremote/exec-implementation.txt
  arduino-cli/compile-error-esp32.txt
  platformio/build-failure.txt
  micropython-org/ESP32_GENERIC_S3.html    # the download page, for link picking
```

These feed `esp::parse_report`, `esp::diagnose`, `esp::progress_from_line`,
`device::pick_micropython_link`, `device::device_fs_ls` and the new
`diagnosis::FailureReport` with no process spawned. Inline constants move into
files as the set grows, so a new esptool release is a new fixture directory
rather than an edit to a string literal.

**Layer 2 — protocol, against the real binary.** Spawn
`CARGO_BIN_EXE_anode serve` on a temporary socket, drive it with a client,
assert the JSON. `tests/agent_mcp.rs` already does exactly this for the MCP
bridge, including asserting that unimplemented tools are absent from
`tools/list` — a pattern worth keeping, because a tool advertised before it
works is worse than one that is missing.

Three environment guards make this hermetic:

| Variable | Effect | Exists today |
| --- | --- | --- |
| `ANODE_CONFIG_DIR` | Settings, policy and provider registry go here | yes |
| `ANODE_DISABLE_HARDWARE_PROBE` | `chip_probe_is_useful` returns false; nothing resets a board | yes |
| `ANODE_RUNTIME_DIR` | Socket, host lock and lease directory | new |
| `ANODE_FAKE_PORTS` | JSON array of `PortIdentity`; replaces `list_serial_ports` | new |
| `ANODE_TOOL_STUB_DIR` | Prepended to `toolchain::extra_search_dirs` | new |

`ANODE_TOOL_STUB_DIR` holds scripts named `esptool`, `mpremote`, `arduino-cli`
that print a fixture and exit with a chosen status. That is what lets a test
drive a whole `firmware.flash` job — lease, download, write, progress parsing,
`settle_after_flash`, truthful completion — end to end with no board. The
fixture is real captured output, so the parsers under test are being fed what
they will actually see.

`ANODE_FAKE_PORTS` fabricates hardware, which is a capability no production
process should have. It is honoured only when `ANODE_ALLOW_FAKE_HARDWARE=1` is
also set, and the host refuses to listen on a non-test socket while either is
set, logging loudly.

**Layer 3 — hardware, opt-in.** `#[ignore]`d tests run with
`ANODE_TEST_DEVICE=/dev/cu.usbmodem…` against a known board. They cover what no
fixture can: that a board actually comes back after a flash, that
`REAPPEAR_TIMEOUT` is long enough for a re-enumerating native-USB chip, that
the REPL's `\x03\x03\x02` sequence produces a prompt, and that a cross-process
lease really does stop a second process. These run on a developer's desk and in
a hardware lab, never in ordinary CI.

**What is not tested and should be said so.** `docs/architecture.md` already
records that physical attach/reconnect and firmware writes need hardware
validation, and that the GPUI UI has no automated tests because `gpui-kit`'s
`test-support` feature cannot currently resolve. Neither changes here. What
does change is that the server, the CLI and the MCP server have no GPUI
dependency at all, so layers 1 and 2 cover them completely without that
blocker.

---

## 11. Implementation plan

Each phase ships something usable on its own.

**Phase 0 — substrate.** Split `anode-core` out with no `gpui-kit` dependency;
move `boards`, `hardware`, `esp`, `device`, `toolchain`, `profiles`, `project`,
`repl`, `recovery` across; widen the `pub(crate)` items the server needs. Make
`PortLeases` cross-process with `flock` and a `LeaseHolder` payload, and route
the GUI's existing lease acquisitions through it unchanged. Add
`diagnosis::FailureReport` and make `esp::diagnose` and
`recovery::RecoveryKind` both feed it; keep both call sites working.

*Useful on its own:* it fixes a bug that exists today — the GUI and a terminal
running `mpremote` can take one port simultaneously and produce garbage — and
the failure messages get better in the window.

**Phase 1 — the host and the read-only surface.** `HardwareService` with the
device registry, the probe cache and the event bus; the Unix socket transport;
`hello`, `devices.*`, `catalog.query`, `toolchain.status`, `leases.list`,
`diagnose`. `anode serve`, and the CLI commands `status`, `devices`,
`identify`, `pin`, `catalog`, `doctor`, `leases`, `explain`, with `--json`.
Host election, auto-start and idle timeout.

*Useful on its own:* a headless Pi can answer "what is attached, what is it,
can I program it, and what is missing" — with the confidence ladder intact —
and so can a shell script.

**Phase 2 — jobs and flashing.** `JobRegistry`, the job state machine, bounded
event logs, cancellation with the write-in-progress exception.
`firmware.preview` / `firmware.flash` with confirmation tokens, generations,
progress, `settle_after_flash` in the result, the one `slowed()` retry, and the
`WaitingForUser` path for bootloader volumes. `anode flash` with `--yes` and
the §8.4 exit codes. The policy file and `supervised` / `read_only` modes.

*Useful on its own:* CI can flash a fixture board before an integration suite
and tell a dead board from a failed write.

**Phase 3 — MCP.** `anode mcp`: the twelve tools, the §9.1 envelope, `wait_ms`,
the `poll` hint, progress notifications, cancellation mapping, the resources
and the three prompts. The GUI gains the approval dialog for `supervised`
operations initiated from outside the window.

*Useful on its own:* this is the point at which an agent in a repo can
discover, identify and flash a board, and read a failure.

**Phase 4 — execution.** `device.exec`, `device.stop`, `device.fs`, the REPL
session model with its ring buffer and long poll, `project.build` and
`project.upload` for all four runtimes, `toolchain.install`. `anode run`,
`anode repl`, `anode fs`, `anode upload`, `anode grant` and `autonomous` mode.

*Useful on its own:* the full inner loop — write code, upload, run, read the
traceback, fix — without a window.

**Phase 5 — convergence.** The GUI routes its own device work through
`HardwareService` instead of spawning threads directly, so the window and the
agent see one job list, one lease set and one probe cache. The ACP bridge's
workspace tools and this surface merge behind one dispatcher;
`anode_board_status` retires in favour of `anode_devices`. Windows named-pipe
transport.

---

## 12. Open questions

These are open, not deferred, and each one has a decision that has to be made
by someone before the phase that needs it.

1. **Should the daemon always be the host, with the GUI as a client?** §2.2
   makes the GUI the preferred host because it already owns buffers and
   selection. The inverse is architecturally cleaner and would make the GUI and
   an agent genuinely symmetric, but it is a large rewrite of
   `workspace_state.rs`'s device paths. Phase 5 is where this gets decided; the
   lease and job design is deliberately neutral between them.

2. **Windows transport.** A named pipe needs either tokio (which `anode-core`
   otherwise avoids) or a small `windows-sys` wrapper. And Windows cannot
   enumerate bootloader volumes at all today, so `capabilities.boot_volumes` is
   `false` there and half the `FlashMethod` variants are unreachable.

3. **Unifying `esp::FailureKind` and `recovery::RecoveryKind`.** §6.3 defines
   the wire taxonomy and feeds it from both. Whether the two Rust enums should
   eventually collapse into `diagnosis::FailureKind`, or stay as two
   specialised classifiers behind it, is unresolved. Collapsing risks losing
   `RecoveryKind::General`, which has no failure behind it at all — it is the
   "connection help before anything went wrong" entry point.

4. **Binary device-filesystem writes.** `device.fs write` is UTF-8 only in v1.
   `mpremote fs cp` handles binary fine; the question is whether to base64 it
   through JSON, cap it lower, or add a side channel.

5. **Firmware provenance.** `image.verified` is permanently false (§4.1)
   because neither micropython.org nor circuitpython.org publishes signatures
   Anode fetches. Should Anode pin and check SHA-256 digests it has seen
   before, so a changed artefact at a stable URL is at least noticed? That is a
   real improvement and a real maintenance burden.

6. **`ANODE_FAKE_PORTS` in a shipped binary.** §10.2 guards it behind a second
   variable and a refusal to serve on a non-test socket. The alternative is a
   `#[cfg(feature = "test-hardware")]` that is simply absent from release
   builds, at the cost of testing a binary that is not the shipped one.

7. **Multiple hosts for multiple users on one machine.** The design is
   per-user: a per-user runtime directory, a per-user socket. Two users with
   boards on one machine get two hosts, and the `flock` lease directory is
   per-user too, so they cannot see each other's leases — which means they can
   fight over a port. A system-wide lease directory would fix it and introduces
   a permissions problem. Deferred until someone actually hits it.

8. **Idle-timeout semantics for an auto-started host.** 15 minutes with no
   clients and no jobs (§2.2) is a guess. A REPL session with no reads is idle
   by that definition but is holding a port and a serial buffer the user may
   care about, so sessions must count as activity — which they do in this
   design, but the number itself is unvalidated.

9. **`device.exec` on a board whose runtime is unknown.** Today it would try
   `mpremote run` and fail with a raw-REPL error. Should it refuse up front
   when `runtime.active` is `null` and insist on a runtime check first? That
   costs a lease and a few seconds on every exec, which is why it is a question
   rather than a rule.

---

## Appendix A — vocabulary

Every identifier an agent will see, and where it comes from in the code.

| Wire value | Rust source |
| --- | --- |
| `runtime`: `micropython`, `circuitpython`, `arduino`, `native` | `boards::Runtime::id()` |
| `chip`: `esp8266`, `esp32`, `esp32s2`, `esp32s3`, `esp32c3`, `esp32c6`, `esp32h2`, `rp2040`, … | `boards::Chip`, named as `esptool_name()` spells the Espressif ones |
| `confidence`: `pinned`, `identified`, `chip_detected`, `best_guess`, `unidentified` | `boards::BoardMatch::confidence()`, snake_cased |
| `evidence.source`: `user_override`, `esptool_probe`, `circuitpy_volume`, `repl_banner`, `usb_product_id`, `usb_shared_descriptor`, `catalog_default` | §1 |
| `flash_method.kind`: `esptool`, `mass_storage`, `dfu_util`, `bossac`, `teensy_loader`, `unsupported` | `boards::FlashMethod` |
| `tool`: `python`, `mpremote`, `esptool`, `arduino-cli`, `platformio`, `esp-idf`, `dfu-util`, `bossac`, `picotool`, `teensy-loader`, `avrdude` | `toolchain::Tool::id()` |
| `location.kind`: `executable`, `python_module`, `missing` | `toolchain::Location` |
| `chip.state`: `found`, `running`, `silent`, `failed`, `not_probed` | `workspace_state::ChipProbe` |
| `job.state`: `queued`, `blocked_on_confirmation`, `waiting_for_lease`, `waiting_for_user`, `running`, `succeeded`, `failed`, `cancelled` | §5.1 |
| `job.kind`: `identify`, `flash`, `build`, `upload`, `exec`, `device_fs`, `tool_install` | §5.1 |
| `phase`: `downloading`, `downloaded`, `connecting`, `identifying`, `preparing`, `erasing`, `writing`, `verified`, `restarting`, `settling`, `awaiting_volume` | `esp::progress_from_line` + §4.2 |
| `failure_kind`: `port_busy`, `access_denied`, `disconnected`, `no_answer`, `wrong_chip`, `link_unstable`, `raw_repl_failed`, `volume_missing`, `ambiguous_volume`, `tool_missing`, `build_failed`, `timeout`, `unknown` | §6.3 |
| `error.code` | the closed set in §9.1 |
| `surface`: `gui`, `cli`, `mcp`, `acp` | §2.4 |
| `policy.mode`: `read_only`, `supervised`, `autonomous` | §9.2 |
