# Native services

Service operations are explicit. `setup`, `probe`, `doctor` and foreground `run` never install,
start or enable a daemon. Installation starts the service and enables subsequent automatic
starts. It can open the selected camera and authenticated listeners: invoke it only when ready.

```sh
# macOS, from a logged-in GUI session:
tethercam service install
tethercam service status
tethercam service uninstall

# Linux system manager, using an administrator-installed binary:
sudo /usr/local/bin/tethercam service install
sudo /usr/local/bin/tethercam service status
sudo /usr/local/bin/tethercam service uninstall

# Linux user manager, while its user bus is available:
tethercam service install --user
tethercam service status --user
tethercam service uninstall --user

# Linux system manager, multiple cameras via per-instance systemd units:
sudo /usr/local/bin/tethercam service install --instance cam-1
sudo /usr/local/bin/tethercam service status --instance cam-1
sudo /usr/local/bin/tethercam service uninstall --instance cam-1
```

`service --help` describes syntax. Runtime flags (`--config`, `--simulate`, `--no-discovery`)
are intentionally not service flags. The installed command is the absolute currently running
executable followed by `run --config` and the fixed standard config path. Move a Linux system
binary into `/usr` or `/opt` before installing; a Cargo build in a home directory is deliberately
rejected, because `ProtectHome=yes` hides it. Keep the executable and its parents owned by root
or the installing user, without group/other write permission. Executable validation happens before
any service file or account is published: the eventual identity needs traversal on every ancestor
and read/execute access to the binary. System installs conservatively require other traversal and
other read/execute (normally `0755`); they do not guess the not-yet-created account's UID/groups.
User installs accept owner access for caller-owned paths and otherwise require other access.
Group-only access is intentionally not inferred. A root-owned `0700` binary or ancestor is
therefore rejected for a non-root system service rather than installing an unusable unit.
Reinstall after uninstall if the
binary path changes. A changed template/path is a conflict, not permission to overwrite a unit.

| Scope | Files |
| --- | --- |
| macOS user | `~/Library/LaunchAgents/net.tethercam.agent.plist`, config `~/Library/Application Support/tethercam/config.toml`, `~/Library/Logs/tethercam/stdout.log` and `stderr.log` |
| Linux user | `~/.config/systemd/user/tethercam.service`, config `~/.config/tethercam/config.toml` |
| Linux user (`--instance NAME`) | `~/.config/systemd/user/tethercam@<name>.service`, config `~/.config/tethercam/<name>/config.toml` |
| Linux system | `/etc/systemd/system/tethercam.service`, `/etc/sysusers.d/tethercam.conf`, `/etc/udev/rules.d/70-tethercam.rules`, config `/var/lib/tethercam/config.toml` |
| Linux system (`--instance NAME`) | `/etc/systemd/system/tethercam@<name>.service`, shared `/etc/sysusers.d/tethercam.conf` and `/etc/udev/rules.d/70-tethercam.rules`, config `/var/lib/tethercam/<name>/config.toml` |

These fixed paths intentionally do not follow `XDG_CONFIG_HOME`. If foreground setup used a
custom path, it is a separate config, not silently copied into a daemon. To reuse an identity,
prepare the service's documented config path with `setup --config PATH` first, or move the
protected file there while stopped. For a Linux system migration, stage the config as root-owned
mode `0600` in the protected service directory; moving a user-owned file preserves its ownership,
which the installer rejects. Installing validates an existing single-camera or multi-camera `[[cameras]]` config, or creates a
default mode-`0600` single-camera config with fresh credentials and identity when absent
(`load_or_create_process`, sharing `load_or_create_generic` with `Config::load_or_create` and
foreground `Command::Setup`'s `load_or_create_single_slot`, which still rejects multi-camera
configs without overwriting them). Installation and
status never print credentials. For adoption of a single-camera config, use `setup --config PATH`
privately as the file's
owner, e.g. `sudo -u tethercam /usr/local/bin/tethercam setup --config /var/lib/tethercam/config.toml`
for a system service. Never put credentials in command arguments, environment or unit files.

Files are atomically published without clobbering existing contents and directory entries are
synced. New directories are `0700`, files `0600`. Existing unit/rule/sysusers contents must match
exactly, with secure ownership, permissions and no symlinks or hardlinks. Existing ancestors
must be real directories, owned by root or the expected user and not group/other writable.
Symlinked home/install paths are rejected; choose a real canonical home/binary location.
Privileged config ownership changes walk from the trusted root through no-follow directory
handles, open the final file without following symlinks, validate that opened inode's type,
owner, permissions and single-link policy, and apply `fchown` to the same handle. Directory
ownership uses the same descriptor-relative validation. The service account can replace its
config entry during reinstall, but cannot redirect root's ownership change to another target.
Run lifecycle commands serially; concurrent administrative lifecycle operations are not coordinated.

`install` is repeatable: matching files, credentials and UUID are preserved; systemd reloads and
idempotently enables/starts the unit; launchd bootstraps only an unregistered agent and kickstarts
a registered non-running agent without killing a running one. A failed step leaves matching files
for a repeat invocation, not a half-rollback that loses an identity. systemd executable paths do not use environment-dollar expansion; subsequent arguments escape
literal dollars as `$$`. systemd itself rejects quotes and backslashes in executable names even
after unquoting, so Linux service installation rejects such binary paths before writing anything.
Spaces, dollars and percent signs in executables are supported. Config arguments and launchd
paths additionally support escaped quotes/backslashes. Native command output is never echoed, and subprocess environments retain only the user-bus locator variables, a fixed
`PATH` and `LC_ALL=C`, not arbitrary inherited tokens or loader settings.

`status` never mutates anything. It distinguishes `absent`, `installed, not loaded`, `inactive`,
`active` and `failed`. Unrelated/insecure files and manager/permission errors are typed errors,
not reported as absence. systemd uses `show`'s machine property keys; launchd checks the GUI
domain and uses `list <label>`'s property dictionary scalar `PID` / `LastExitStatus`, not its
human summary table. A running PID takes precedence over a previous exit failure; a stopped
process with nonzero exit status is failed. Unknown/malformed native replies fail closed.
State is an observation, not a readiness probe or a guarantee of future process health.

`uninstall` stops and unloads/disables before removing matching generated files; on Linux, it skips
`systemctl disable --now` when `status == Status::Unloaded` (interrupted or partial install) while
still removing matching files and running `daemon-reload`. A failed stop
never removes them. After a successful stop, a protected `<unit-stem>.uninstall` receipt beside
the unit preserves its exact matching template until generated-file removals, directory syncs,
daemon reload and udev reload have all completed. Retry `uninstall` after any failure, including
an unlink that succeeded before its sync failed. A matching receipt authorizes cleanup of the
cached inactive manager job even after the unit file is gone; an unrelated registered job or
unrelated/insecure receipt is still rejected. `install` and `status` reject a pending receipt:
finish `uninstall` first. Receipt removal happens only after the manager has forgotten the unit,
so an interruption in that final directory sync can also be retried. It retains config, credentials, logs, and the Linux
system account/group: deleting an account or another application's data is not uninstall's job.
The Linux system scope requires root for all three operations, including reading protected files.

## Platform behavior and limits

macOS uses `gui/<uid>`'s per-user launchd agent, `KeepAlive`, `RunAtLoad`, a ten-second restart
throttle, an owner-only umask, and separate stdout/stderr files under `~/Library/Logs`. No root
LaunchDaemon is installed. A GUI login/domain is required; an unavailable domain is an error.
Logs are not rotated by this installer, see [Run counters and the log bound](#run-counters-and-the-log-bound).
Reinstallation checks existing logs only through protected metadata, never by
reading or truncating their contents. Unit/rule/control-file comparisons use a bounded reader
and reject files above 65,535 bytes; a growing or unrelated file cannot cause an unbounded read. The foreground runtime logs only sanitized lifecycle categories.

Linux requires systemd with `/usr/bin/systemctl`, `/usr/bin/systemd-sysusers`, `/usr/bin/getent`,
`/usr/bin/id` and `/usr/bin/udevadm` for system installation. The dedicated `tethercam` account
has `/var/lib/tethercam` as its home and `/usr/sbin/nologin` as its shell. A preexisting account
with incompatible identity/home/shell is rejected. The system config directory and file are
owned by that account/group, not made world-readable. System units use `Restart=on-failure`,
`NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=yes`, an owner-only umask, and the
state directory (`ReadWritePaths`) as the sole explicit writable path. `DevicePolicy=closed` plus
`DeviceAllow=char-usb_device rw` and `DeviceAllow=char-video4linux rw` permits USB and V4L2
character devices across hotplug bus/device and `/dev/videoN` numbers; there is no
`PrivateDevices=yes`, which would hide the camera. The cgroup allowance is subsystem-wide,
not a pretend stable per-camera device number; udev rules narrow access to Sony (`054c`) USB
devices, Still Image Capture (`060101`) USB cameras from Canon (`04a9`), Nikon (`04b0`), and
Fujifilm (`04cb`), and `uvcvideo`-bound `video4linux` nodes, and disable USB autosuspend
(`ATTR{power/control}="on"`) for Logitech Brio 4K devices (`046d:085e` and `046d:086b`). No
privileged capability is granted. Linux logs use the journal.

The `.deb` packages additionally install vendor units under `/usr/lib/systemd/system/`:
`tethercam.service` (with `StateDirectory=tethercam`, mode `0700`, reading
`/var/lib/tethercam/config.toml`) and `tethercam@.service` (a template unit reading
`/etc/tethercam/%i.toml`), plus `/usr/lib/sysusers.d/tethercam.conf` and
`/usr/lib/udev/rules.d/70-tethercam.rules`, with no maintainer scripts. By contrast,
`tethercam service install` (and `--instance <name>`) writes concrete admin units under
`/etc/systemd/system/` using `/var/lib/tethercam/config.toml` (or
`/var/lib/tethercam/<name>/config.toml`) with `ReadWritePaths`; per systemd precedence, those admin
units shadow the vendor units in `/usr/lib/systemd/system/` for matching unit names. The udev rule
gives `tethercam` group `0660` access plus `TAG+="uaccess"` (for a local active session) to Sony
(`054c`) USB devices, Still Image Capture (`ID_USB_INTERFACES="*:060101:*"`) USB cameras from Canon
(`04a9`), Nikon (`04b0`), and Fujifilm (`04cb`) (leaving non-camera peripherals such as Canon
printers/scanners untouched), and `uvcvideo` `/dev/video*` capture nodes (overriding the distro
default `GROUP="video"` on matched `uvcvideo` nodes), and disables USB autosuspend
(`ATTR{power/control}="on"`) for Logitech Brio 4K devices (`046d:085e` and `046d:086b`). Rules are reloaded by `tethercam service install` (or manually after
installing the `.deb`), but existing devices are not retriggered: reconnect the camera after initial
rule installation. This grants access to those supported camera USB vendors and UVC video devices,
not arbitrary USB vendors; USB permissions are not a
defense against a device spoofing vendor IDs. Check any host-specific udev overrides when
troubleshooting. The sysusers group is not used to add arbitrary login users.

A user manager cannot install a global udev rule or create an account without administrator
privileges. `--user` therefore only installs its user unit; an administrator must first provision
USB access (the system installer supplies the rule), or the active desktop session must already
have suitable permissions. Headless users may need administrator-managed group membership and
login renewal. The user unit keeps `NoNewPrivileges` and restart policy but omits `ProtectSystem`,
`ProtectHome` and device-cgroup directives: user namespaces/device-controller delegation are not
universally available, and emitting mandatory inaccessible namespaces would prevent startup.
No privilege escalation, global rule installation, lingering change or bus creation is attempted
by a user install. User services normally stop on logout unless an administrator enables lingering.

### Hardware VA-API encoding under systemd

Default generated and `.deb` system units intentionally omit DRM device access and
`SupplementaryGroups=render` (or `video`) to stay least-privilege for pure-software builds and avoid startup
failures on minimal hosts without a `render` group.

To enable `--features hw-vaapi` (`[streams] encoder = "vaapi"` or `"auto"`) under a hardened
system unit, create an explicit drop-in at `/etc/systemd/system/tethercam.service.d/vaapi.conf`
(or `/etc/systemd/system/tethercam@<name>.service.d/vaapi.conf` for a named instance). `.deb`
installs also place the template unit `/usr/lib/systemd/system/tethercam@.service`, so
`vaapi_systemd_dropin` checks it too: add `/etc/systemd/system/tethercam@.service.d/vaapi.conf` or
expect the conservative warning:

```ini
[Service]
SupplementaryGroups=render
DeviceAllow=char-drm rw
Environment=MESA_SHADER_CACHE_DISABLE=1
```

Apply the drop-in with `sudo systemctl daemon-reload && sudo systemctl restart tethercam` (or
`tethercam@<name>`). Verify ownership and group of the configured `[streams] vaapi_device` node
(or the probed render node, such as `/dev/dri/renderD128`, when unset): it is normally `render`,
though some distributions use `video` instead (adjust `SupplementaryGroups=` to match).

Under `ProtectSystem=strict` (with `ReadWritePaths` limited to the state directory and no writable
home cache directory), Mesa and `libva` drivers cannot write shader caches to their default path.
In the same `vaapi.conf` drop-in, either disable shader-cache writes with
`Environment=MESA_SHADER_CACHE_DISABLE=1`, or grant a dedicated cache directory with
`CacheDirectory=tethercam` (or `tethercam/%i` for named instances) and
`Environment=XDG_CACHE_HOME=/var/cache/tethercam` (or `/var/cache/tethercam/%i`). The default
generated and `.deb` unit templates leave shader-cache settings unconfigured.

`tethercam service install` and `uninstall` leave `.service.d/` drop-ins untouched (managing the
primary unit file, receipts, and shared `sysusers`/`udev` files only), so reinstalls do not
conflict. `--user` units omit `DevicePolicy=closed`, so the logged-in user only needs read/write
access to the render node (typically via the `render` or `video` group).

When H.264 encoding (main or sub-stream) is enabled with `streams.encoder = "vaapi"` or `"auto"`,
`tethercam doctor` and `tethercam doctor --report` also run a warning-only
`vaapi_systemd_dropin` check (`present`, `missing`, or `n_a`; never fails `doctor` on its own). It
scans both `/etc/systemd/system` and `/usr/lib/systemd/system` (up to `16,384` entries per
directory) for `tethercam.service` and `tethercam@*.service` (template and concrete instance units)
and requires every discovered unit to grant VA-API access conservatively. For each unit, it inspects
up to `64` directory entries per `.d/` directory (non-hidden `*.conf` files parsed, skipping
dotfiles starting with `.`),
merging by basename in `systemd.unit(5)` precedence order: for concrete `tethercam@<name>.service`
units, `/usr/lib/systemd/system/tethercam@.service.d` ->
`/etc/systemd/system/tethercam@.service.d`, then always `/usr/lib/systemd/system/<unit>.d` ->
`/etc/systemd/system/<unit>.d`. Later directories mask equal basenames (instance over template,
`/etc` over vendor), and distinct basenames are applied lexicographically across all directories.
Inside `[Service]` only, keys and values are trimmed around `=`, empty assignments reset prior
values (`SupplementaryGroups=` or `DeviceAllow=`), `SupplementaryGroups` must include token
`render` or `video`, and `DeviceAllow` must match `char-drm <mode>` with both `r` and `w` in `[rwm]`.
Missing unit directories and missing `.d/` directories are ignored (`n_a` if no unit exists and no
scan error or truncation occurs). Any unreadable, symlinked, non-regular, oversize (`> 65,535`
bytes), or non-UTF-8 drop-in file, unreadable or non-directory `.d/` path, mid-stream `read_dir`
error, trailing `\` line continuation, non-assignment line inside `[Service]`, or truncated scan
fails closed to `missing` (with a truncation warning in human output).

### Multi-camera instances (`--instance`)

Linux supports running multiple cameras concurrently as isolated per-instance `systemd` units
(`tethercam@<name>.service`, concrete admin unit files under `/etc/systemd/system/` or
`~/.config/systemd/user/`), in either system or `--user` scope. On system installs, these concrete
units shadow the `.deb` package's vendor `/usr/lib/systemd/system/tethercam@.service` template
(`/etc/tethercam/%i.toml`). macOS rejects `--instance` with `Error::Unsupported`.

- **Instance names**: `1..=64` ASCII bytes starting with a lowercase letter or digit (`[a-z0-9]`),
  with remaining bytes limited to `[a-z0-9_-]`. Uppercase letters, whitespace, control characters,
  `.`, `/`, `%`, and `@` are rejected.
- **Isolated config, state, and receipts**: each instance receives its own config directory and
  file (`/var/lib/tethercam/<name>/config.toml` for system installs with
  `ReadWritePaths="/var/lib/tethercam/<name>"`, or `~/.config/tethercam/<name>/config.toml` for
  `--user` installs), its own generated `endpoint_uuid` and credentials, and its own
  `tethercam@<name>.uninstall` receipt beside the unit. Both `/var/lib/tethercam` and
  `/var/lib/tethercam/<name>` (plus `config.toml`) are owned by `tethercam:tethercam` on system
  installs.
- **Distinct ports and camera selectors**: configure each instance's `config.toml` with distinct
  `onvif_port` and `rtsp_port` values so listeners do not collide, and select each camera
  explicitly (for example via `[camera] serial`, `usb_port`, or `device_path`).
- **Sibling-aware shared system files**: installing a system instance publishes or verifies (and
  migrates from legacy rules if present) the shared `/etc/sysusers.d/tethercam.conf` and
  `/etc/udev/rules.d/70-tethercam.rules` files. On any system `uninstall` (default or
  `--instance`), `/etc/sysusers.d/tethercam.conf` and `/etc/udev/rules.d/70-tethercam.rules` are
  removed (with `udevadm control --reload-rules`) **only** when uninstalling an installed or resuming
  system unit that is the last remaining `tethercam` system unit or `.uninstall` receipt in
  `/etc/systemd/system`; if any sibling unit or pending receipt remains (or if the target unit was
  never installed or resuming), shared sysusers and udev files are preserved so sibling instances
  continue running.

### Single-process multi-camera (`[[cameras]]`)

`tethercam run` (both foreground and under `tethercam service install`) also supports running up
to `64` logical cameras (`MAX_CAMERA_SLOTS`) in
one process via `[[cameras]]` tables in `config.toml` (`docs/architecture.md` documents the full
validation rules). Pre-stage a valid owner-only (`0600`) `[[cameras]]` file at the service's
config path before running `tethercam service install` (installing validates it via
`load_or_create_process`, fails closed on invalid `[[cameras]]` configs, and creates a default
single-camera config only when the file does not exist). Each slot declares its own `id`, `camera_backend`, `rtsp_port`/`onvif_port`
(or distinct bind addresses), `device_name`, `endpoint_uuid`, `[cameras.credentials]`, and
`[cameras.camera]` physical selectors (`device_path` for `v4l2`, `usb_port`, `serial`, `vendor_id`,
or `product_id`; `stream = "rgb" | "ir"` does not disambiguate a physical device). `icc` is
rejected when multiple slots are configured, `--backend` is rejected on multi-camera `run`
and `doctor`, `tethercam setup` rejects multi-camera configs (including racing `[[cameras]]`
creation via `load_or_create_single_slot`), and `[[cameras]]` shares UDP `3702` through one
`discovery::Dispatcher` (`--no-discovery` remains optional to suppress announcements).
`tethercam cameras` with a multi-camera config and no `--backend` lists each configured backend
(`usb` and/or `v4l2`, without serials) using `Config::unconfigured`; passing `--backend` lists that
backend explicitly. When more than one slot runs (`slots.len() > 1`), stdout lines are prefixed
with `[<slot>] ` and tracing runs inside an `error_span!("camera", slot = ...)` propagated across
media pipeline `spawn_blocking` workers (`pipeline::spawn_worker`, with the active dispatcher) and
MQTT tasks. Only live physical
dual-camera Sony+UVC and UniFi Protect / Home Assistant multi-camera enrollment remain pending
hardware verification.

## Starting without a camera

The installed service starts, and stays up, whether or not the camera is connected, awake or in PC
Remote mode. RTSP and ONVIF HTTP bind at startup (so a busy port fails the unit at once), answer
`503` until the first live-view frame defines the stream, and the authenticated
`GET /tethercam/status` reports `waiting` or `ready` with battery and power. WS-Discovery starts
announcing when the camera is ready. Unplugging or power-cycling the camera returns the service to
`waiting` without a restart; a valid live-view size change (e.g. switching between photo 3:2 and
16:9 or movie mode on an A7 III, or returning at another valid size) reconfigures the encoder,
RTSP SDP, and ONVIF profiles in place and closes active RTSP sessions cleanly so clients reconnect
without restarting the process (invalid dimensions still fail closed and exit cleanly so the
manager's restart policy applies). See [`architecture.md`](architecture.md#waiting-for-the-camera).

### macOS and the `icc` backend

An installed agent runs `run --config` like a foreground run, so selecting `camera_backend = "icc"`
in the service's config file is all that changes (select the camera there with `camera_id`, found with
`tethercam cameras`; an unset key refuses several attached devices, and a set key waits for its device,
never falling back): the agent's main thread runs the `ImageCaptureCore`
run loop and the application runs joined beside it ([macOS camera](macos-camera.md)). A camera removal
quarantines the native runtime for the rest of the process. The process then shuts down in order and exits
with status 75, and `KeepAlive` restarts it after the throttle. So does a native command that never
completes: if every discovery is answered busy for 300 s, the service restarts the same way
(`icc_busy_limit_exceeded` in the log) instead of sitting at `waiting` until killed by hand. Under `icc` a stop waits for the native
join, which can wait forever if the framework never calls back; `ExitTimeOut` 0 keeps launchd from
sending `SIGKILL`. One graceful `SIGTERM` stop followed by an automatic restart (new `run_id`, `ready`) was
observed on hardware; camera consent, signing, screen lock and reboot are not validated. One-shot commands (`tethercam cameras`, `probe`, `doctor`) under `icc` are bounded the other
way: if native cleanup has not settled 60 s after the command's output is written, they exit with status
69 and a notice, never hanging; the service is not watched this way.

## Run counters

The runtime counts what happened, so "what happened in the last 24 hours" is answerable from the
log and one HTTP call. Counts only: totals since the process started, never a device identity,
address or payload. Each counter is a relaxed atomic, so the frame path takes no lock.

| Counter | Counts | Incremented |
| --- | --- | --- |
| `uptime_secs` | Monotonic seconds since the process started. A wall-clock step cannot move it; it does not advance while the host sleeps | Read from the start time |
| `run_id` | A random 16-digit hex identifier of this process run, in the status document only (appended last). Names nothing about the device or host | Drawn once at start. Differs after every restart |
| `frames_fetched` | Camera frames fetched for the stream (live-view frames, or full-resolution stills when `streams.capture_mode = "still"` is active) | `SupervisorState::publish_payload`, `src/supervisor/actor.rs` |
| `frames_served` | Paced frames processed for subscribers (decoded, encoded and offered to the RTP queues), duplicates that hold the frame rate included. A frame whose queue was full or closed counts here and in `frames_dropped` | After each processed frame in `Pipeline::run_with_worker`, `src/supervisor/pipeline.rs` |
| `frames_dropped` | Fetched frames replaced before they were emitted (counted independently per active main and sub pacer), transient malformed frames skipped, plus frames whose packets met a full or closed client queue (also counted in `queue_drops`), once per stream | `StreamPacers::push_and_account` / `account_drops`, `FrameHealth::record_transient_error`, and `publish`, `src/supervisor/pipeline.rs`. Overrun drops count independently across both main (`StreamPacers::main`) and sub (`StreamPacers::sub`) pacers while each stream has a subscriber (main H.264/MJPEG for `main`, sub H.264 for `sub`), matching `publish`'s once-per-stream accounting (e.g., when both overrun simultaneously, or when `[streams.sub]` runs at a lower FPS than the camera, such as `15 -> 10 fps`, normal sub-pacer decimation adds roughly `main_fps - sub_fps` per second alongside overrun and full-queue drops) |
| `reconnects` | Sessions that reached live view after an earlier one | `Counters::session_ready`, when a session's first frame arrives |
| `session_restarts` | Sessions that ended with an error (unplug, power-off, transport failure, a refused handshake) | The `camera_disconnected` branch of `Supervisor::run`, logging granular static `sony_session_*` reasons (`disconnected`, `timeout`, `stall`, `transport`, `busy`, `response`, `framing`, `state`, and `macos-icc` `icc`). Consecutive pre-ready session failures back off exponentially from `100 ms` to `60 s` |
| `connect_misses` | Connection attempts that found no usable camera (absent, busy, not in PC Remote mode) | After each `connect`, in `Supervisor::run`. Absent-camera polling stays capped at `5 s` (`RETRY_MAX_DELAY`; about one miss per five seconds while the camera is away), separate from the `100 ms` to `60 s` pre-ready session-failure backoff |
| `snapshots_served` / `snapshots_refused` | Snapshot requests answered with an image / refused or failed | `Control::snapshot`, the seam the ONVIF snapshot endpoint calls |
| `snapshots_fallback` | Opt-in full-resolution still snapshot requests that fell back to live view after a non-fatal still failure (e.g. Movie mode, AF miss, RAW-only, or body without `StillCapture`) | `SupervisorState::snapshot`, `src/supervisor/actor.rs` |
| `samples_processed` | Sampled live-view frames that completed local object detection for an active session | `DetectionWorker::complete_inference`, `src/supervisor/detect.rs` |
| `samples_skipped` | Detection sample intervals skipped because the single in-flight inference was still busy | `DetectionWorker::inspect_sample`, `src/supervisor/detect.rs` |
| `inference_errors` | Sampled frames that failed JPEG decode, detector inference, or blocking-worker execution | `DetectionWorker::complete_inference`, `src/supervisor/detect.rs` |
| `events_emitted` | Lifecycle detection events emitted (`start`, `update`, `end`, `unavailable`) | `DetectionWorker::fan_out`, `src/supervisor/detect.rs` |
| `events_dropped` | Detection events dropped because the bounded outbound MQTT queue was full or closed | `DetectionWorker::fan_out`, `src/supervisor/detect.rs`, and `handle_event_still`, `src/supervisor/actor.rs` |
| `resolution_changes` | Valid mid-stream resolution changes (including still-stream <-> live-view fallback transitions) reconfigured in place without restarting the process | `Pipeline::reconfigure`, `src/supervisor/pipeline.rs` |
| `event_stills_captured` | Event-triggered full-resolution stills captured, validated, and stored in memory | `handle_event_still`, `src/supervisor/actor.rs` |
| `event_stills_skipped` | Event-triggered still requests skipped (cooldown, stale `session_gen`, or full/closed capacity-1 channel) | `DetectionWorker::maybe_trigger_still`, `src/supervisor/detect.rs`, and `handle_event_still`, `src/supervisor/actor.rs` |
| `event_stills_failed` | Event-triggered full-resolution still attempts that failed capture or JPEG validation | `handle_event_still`, `src/supervisor/actor.rs` |
| `queue_drops` | Frames discarded because a stream's bounded client RTP queue was full or closed (a subset of `frames_dropped`) | `publish`, `src/supervisor/pipeline.rs` |

Nothing is fetched or served while no client streams, apart from snapshot refreshes and opt-in
`detect.capture_when_idle`, so the frame counters stay flat with no subscriber by default. The counters reset when the process restarts; a different
`run_id` between two readings is a restart. `tethercam-tools soak` detects that and keeps totals across it
([`soak.md`](soak.md)).

The status endpoint reports them after the camera members, which are unchanged:

```json
{"camera":"ready","battery_percent":87,"power":"usb","uptime_secs":3700,"frames_fetched":51210,"frames_served":50877,"frames_dropped":3,"reconnects":1,"session_restarts":1,"connect_misses":2,"snapshots_served":12,"snapshots_refused":0,"snapshots_fallback":0,"samples_processed":0,"samples_skipped":0,"inference_errors":0,"events_emitted":0,"events_dropped":0,"resolution_changes":0,"event_stills_captured":0,"event_stills_skipped":0,"event_stills_failed":0,"queue_drops":0,"encoder":"software","output_width":1024,"output_height":680,"run_id":"9f3c2a71b0d4e856"}
```

Operators can query `/tethercam/status` directly via `tethercam status [--config PATH]` (distinct
from `tethercam service status`, which checks systemd/launchd manager state) without putting
credentials in shell commands or separate `curl -K` files; it returns verbatim JSON for
single-camera configs or `{"slots":{"<id>":...}}` for multi-camera `[[cameras]]` configs.

Before this, the document was only the camera members, e.g.
`{"camera":"ready","battery_percent":87,"power":"usb"}`. A parser that reads those keys keeps working.
When opt-in `streams.capture_mode = "still"` is configured, the status document also adds
`"capture_mode":"still"` and `"still_stream_fallback":<bool>` before `"run_id"`. Once stream
format is published, it also splices optional `"encoder"` (active H.264 backend name on main, or
sub when main H.264 is disabled), optional `"sub_encoder"` (active H.264 backend name on the
sub-stream, omitted when `None`), and `"output_width"` / `"output_height"` immediately before
`"run_id"`. The `runtime_ready` log similarly records `encoder` (`"none"` when no H.264 encoder is
active) and optional `sub_encoder`; encoder configuration and fallback logs (`encoder_configured`,
`encoder_fallback`) include `stream="main"` or `stream="sub"`, and `encoder_fallback` emits static
`EncodeError::reason()` `snake_case` tags in `reason` (e.g., `"backend_error"`, `"frame_mismatch"`)
rather than raw driver error text.

The runtime also logs one line every five minutes (288 a day, about 400 bytes each) and a final
`run_counters_final` line once shutdown has joined the camera actor. `n/a` marks a value the camera
does not report; the numbers are the status document's:

```text
2026-11-13T18:00:00.000000Z  INFO event="run_counters" camera=ready battery_percent=87 power=usb uptime_secs=3700 frames_fetched=51210 frames_served=50877 frames_dropped=3 reconnects=1 session_restarts=1 connect_misses=2 snapshots_served=12 snapshots_refused=0 snapshots_fallback=0 samples_processed=0 samples_skipped=0 inference_errors=0 events_emitted=0 events_dropped=0 resolution_changes=0 event_stills_captured=0 event_stills_skipped=0 event_stills_failed=0 queue_drops=0
```

### Run counters and the log bound

The service writes no log file of its own. launchd appends stdout and stderr to
`~/Library/Logs/tethercam/stdout.log` and `stderr.log`; systemd writes to the journal. This
project adds no rotation and no logging daemon.

- Volume: steady state is the counts line, about 100 KB a day. The chattiest source is a camera that
  is present but cannot be opened (`camera_open_failed`, one warning per attempt). Attempts back off
  to one per five seconds, so the worst case is about 17,000 lines (a few MB) a day. An absent camera
  logs nothing per attempt
- macOS, no root: launchd opens the files in append mode, so truncating them while the agent runs is
  safe and they restart at offset zero (checked with a throwaway launchd job on macOS):

  ```sh
  du -h ~/Library/Logs/tethercam/*.log
  : > ~/Library/Logs/tethercam/stderr.log
  ```

  Copy the file first if you need its history. `newsyslog` rotation by rename needs root and does
  not help, because launchd keeps writing to the renamed file
- Linux: the journal rotates itself. Cap it with `SystemMaxUse=` in `journald.conf`, or
  `journalctl --vacuum-size=100M`

## Unattended run and soak

`tethercam-tools soak` samples a running service for a long run and writes a counts-only report.
The 24-hour procedure and the recovery checklist are in [`soak.md`](soak.md).

## Shutdown and validation

Stopping a service sends `SIGTERM` and waits for joined runtime cleanup. Idle or stalled ONVIF
HTTP and RTSP connections unblock within `250 ms` on `SIGINT`/`SIGTERM` (`STOP_POLL` /
`write_or_stop`) instead of waiting for full socket read/write timeouts, while responsive peers
still receive their final `Connection: close` reply. systemd uses
`TimeoutStopSec=infinity`; launchd uses `ExitTimeOut=0` (unlimited), so long camera operations
such as a healthy five-minute full-resolution still download can still finish cleanly, shutter
buttons can be released, the PTP session can close, and network/CPU workers can join without a
manager's short default timeout sending `SIGKILL`. This intentionally
means a wedged process can delay stop, uninstall or host shutdown indefinitely. An operator may
force-kill a genuinely wedged process, accepting the camera hygiene consequences. External host
shutdown policies can still impose their own limits; the installer does not modify them.

Tests run the real isolated-file lifecycle with injected native argv/replies and concrete syscall
failure points, verify persisted identity and secret ownership, and cover file/directory swaps
before and after descriptor opening, hardlinks, interrupted cleanup with cached manager state,
and process failures and
malformed replies. Property tests cover arbitrary OS-path bytes and native manager replies.
macOS validates generated temporary plists with `plutil -lint`; hosted Linux validates both
default and per-instance (`tethercam@cam-1.service`) system and user units with
`systemd-analyze verify`. No test installs, starts, enables or reloads
an actual daemon, account or udev rule on the developer's host, and no service test enumerates USB.
