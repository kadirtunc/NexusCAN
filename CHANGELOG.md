# Changelog

All notable changes to NexusCAN are listed here. Format: Keep a Changelog 1.1.0.
Releases are tagged `v<version>-build.<N>`; CI turns the `[Unreleased]` section into the notes of the next
release and the app shows this file under **Help → Changelog**.

## [Unreleased]

### Added
- **Agent: encrypted cloud connection.** `nexuscan agent run` connects to `https://` / `wss://` clouds; set `NEXUSCAN_CA_FILE` to trust a self-hosted CA. A dead cloud link is detected within 10 s and reconnected without affecting the local capture.
- **Agent journal.** See direct client addresses and connection IDs, TX arm events, CAN connection changes, and a thirty-second CAN and TX activity summary with `journalctl -u nexuscan-agent`.
- **Agent: direct live stream for the desktop app over LAN/VPN.** `nexuscan agent run` now serves `wss://<ip>:<port>/ws/live` (Bearer token + pinned TLS fingerprint printed at startup) and runs without any cloud configuration (web-only).
- Connections: Remote agent (direct) — watch a remote `nexuscan agent`'s bus live over LAN/VPN with token and TLS fingerprint pinning. Turning Listen-Only off on such a bus switches the agent to ACK mode (it acknowledges frames).
- **Agent: ACK mode.** The agent's controller acknowledges frames (default; `hw_allow_tx = false` turns it off), so a sender with no other node on the bus no longer repeats each frame thousands of times. The agent transmits data frames only when remote TX is enabled (below), and its status shows the real mode.
- Remote agent: a directly connected client can switch Bus 0 between Listen-Only and ACK mode at runtime over `/ws/live` (`SET_BUS_MODE`). Switching mode disarms TX; refused when `require_hw_listen_only` is set; the cloud bridge always rejects this command.
- **Agent: opt-in remote TX.** Start the agent with `--allow-remote-tx` (or `allow_remote_tx = true`) to let one directly connected desktop arm TX in ACK mode and send frames over `/ws/live`. TX disarms immediately when that client disconnects, goes idle, presses Panic Stop or the agent stops; the cloud can never transmit.
- **Agent: separate ports for the browser web UI and the desktop live stream.** Set `[web] ws_bind` (or `--ws-bind <ip:port>`) to serve the desktop `/ws/live` WebSocket on its own port; `[web] bind` then serves only the browser web UI and its API.
- **Remote agent (direct): transmit from the desktop.** On an ACK-mode remote bus you can now Arm Active Bus and send frames through the agent (agent started with `--allow-remote-tx`). An agent refusal is shown as the arm error; Panic Stop and disarm reach the agent at once; after a reconnect the bus must be armed again.
- **Agent: pair with a code.** `nexuscan agent pair --cloud <url>` prints an `NXC-XXXX-XXXX` code; after you approve it in the cloud web app, the device token is saved to `agent.toml` (owner-only) without being shown. Your other settings and comments are kept.
- **Agent: choose the cloud database.** Set `[cloud] database = "<name or id>"` or `--cloud-database` when a project has several databases. The agent logs which one it uses and refuses to start if the chosen one does not exist.

### Changed
- **Agent starts in ACK mode by default** (`hw_allow_tx = true`), so a sender on a bus without another acknowledging node is no longer stuck retransmitting. Remote TX stays off (`sw_allow_tx = false`). Use `hw_allow_tx = false` (or `require_hw_listen_only = true`) for passive Listen-Only.
- **No NexusCloud references in the app.** The start guide, the Toolpacks dialog and newly generated Simulation panels no longer mention NexusCloud, which is still in development and disabled in releases.
- **Agent: less data on reconnect.** The agent sends its signal database to the cloud only when the cloud does not already have that exact file.

### Fixed
- **gs_usb / candleLight transmit reliability.** A frame is now reported as sent only after the adapter confirms it, so fast transfers such as UDS flashing no longer lose frames silently. A bus that does not acknowledge no longer freezes reception, Panic Stop or disconnect: unconfirmed frames report an error instead.
- **Agent: cloud outages no longer stop it.** The agent stops for good only when the cloud reports a missing, invalid or revoked device token. Any other refusal, such as a proxy error or a cloud database outage, is retried.
- **Cloud bridge: complete frame stream from the desktop.** Frames waiting for a slow connection are kept and sent later. Each update carries its position in the stream and says when frames were left out.
- **SocketCAN: diagnostic frame times.** A fast ECU reply no longer shows an earlier time than the diagnostic request it answers.
- **SocketCAN agent startup.** The agent attaches to an already-up interface and uses the kernel's existing bit timing. Agent deployment, start and stop leave the link and controller mode alone. A Listen-Only request locks software TX, with strict hardware Listen-Only available for a controller that is already silent.
- **Remote agent: first frame after arming.** A frame sent right after arming TX on a remote agent is no longer refused as "not armed".
- **Remote Agent TX.** An explicit `allow_remote_tx = true` lets the desktop arm TX in ACK mode even when the configuration also includes `sw_allow_tx = false`. The desktop recognizes TX permission from older agents and shows whether software TX is currently armed.
- Use **Add LAN / VPN** or **Add Cloud** on the Connections tab to open the corresponding remote agent profile form.
- **Correct cycle times on Linux SocketCAN.** Frames are now stamped with the kernel's receive time instead of the moment the app reads them, so on a busy or slow host (e.g. a BeagleBone agent) a 10 ms message no longer shows a cycle time of ~0.3 ms.

### Security
- **Agent: the cloud device token is no longer part of the connection URL**, so it cannot end up in proxy or access logs. It is sent only in the `Authorization` header.

### Developer
- `scripts/hil/deploy_agent_bbb.sh` now serves the browser web UI on its own port (`WEB_PORT`, default 8081) next to the desktop `wss` port (`PORT`, default 8080), prints both addresses (`https://<ip>:<WEB_PORT>/#token=…`), and deploys in ACK mode by default (`LISTEN_ONLY=true` for passive).
- **CI:** Pushes and pull requests that change only Markdown, `docs/`, `planning/`, `.claude/` or `skills-lock.json` skip the build/test matrix and the release. Branch rules now require the single `CI result` check, which passes for skipped documentation-only runs.
- **Tests:** The Panic Stop write-barrier test no longer fails on slow CI runners (it still fails on an early return), and the trace fuzz targets accept SocketCAN error frames, whose `arb_id` carries the 29-bit error-class mask.

## [0.1.0 build 51] — 2026-11-30

### Added
- **Connections dock: connected time.** A new column next to Bit Rate and Databases shows how long each bus has been connected (`H:MM:SS`). The time comes from the backend, so it survives a page reload and does not restart when you switch between Listen-Only and Active.
- **Simulation: Gear indicator.** Add a Gear instrument from the palette to show the current gear (P, R, N, D, 1–6 …) as a large letter with the full gear strip beside it. Labels come from the signal's value table, or you can edit them in the Inspector.
- **Simulation: Digital cockpit gauge.** Choose Digital cockpit in Gauge appearance for a segmented scale, a value marker and a large digital readout. Gauges can also read one OBD-II PID on demand through an armed Diagnostics connection.
- **Simulation: More gauge designs.** Choose Semicircle for a sweeping arc with a centered readout, or Digital HUD for a large numeric display with a compact scale.
- **MCP: Create a Simulation panel from a DBC.** Supply a file name and base64 DBC bytes to open an editable draft with signal bindings.
- **Trace: ASAM MDF4 import.** Open `.mf4` recordings with up to 100,000 raw CAN/CAN FD data frames. Trace preserves recorded bus channels, relative timestamps, frame flags and payloads.
- **Trace: Open in new window.** Move a Trace session into its own viewer while it records. Close the viewer or choose Return to main window to redock.
- **Receive/Transmit context menus.** Add or edit TX drafts, copy received frames, add decoded signals to Watch, hide live rows, and edit or delete the TX entry under the pointer.
- **Context menus.** Right-click Trace, RX/TX, Connections and Plotter for local actions or a one-time browser menu.
- **MCP: Arm Active Bus requests.** MCP can request Active Bus for one connected channel. NexusCAN requires fresh desktop approval and leaves the saved profile unchanged.
- **DBC Studio: Edit DB.** Each database row now has an **Edit DB** button that opens a full DBC editor (messages,
  signals, ECUs, value tables, bit matrix and communication matrix) with Save (overwrite) and Save As.
- **DBC editor: drag signals in the bit matrix.** Grab a signal cell and drop it on another bit to change its start bit;
  a ghost preview shows the new position, overlaps (warning) and out-of-range drops (blocked). Esc cancels.
- **DBC editor: multiplexer page selector.** The bit matrix now has a page combobox per multiplexer switch (including
  cascaded sub-switches); it shows only the signals active on the chosen page, or all pages overlaid.
- **DBC editor: Network Nodes graph.** The ECUs view has a Table | Graph toggle; the graph shows which ECU transmits
  to which (TX solid, RX dashed), a hover tooltip lists the messages, a right-hand details sidebar shows each ECU's incoming and outgoing
  messages and signals (or an edge's messages), optional edge labels, and node positions are remembered.
- **CSS Electronics CANsub.2 / CANsub.4 support.** Connect over USB or Ethernet on Windows, macOS and Linux, with
  hardware timestamps and device-enforced Listen-Only. Devices are found automatically (mDNS) or added by host/IP and
  Device ID; Panic Stop also clears the device's TX queue and periodic jobs. The sample point is picked
  automatically (closest to 80 %), so CAN-FD settings such as 500 kbit/s / 5 Mbit/s open; replayed frames never hide
  the TX confirmation of your own frames in the trace. Bitrate combinations the device cannot run are greyed out in
  the connection dialog.
- **`nexuscan cansub-selftest <host>`.** Command-line acceptance test for CSS Electronics CANsub devices: Listen-Only
  receive statistics, clock offset and error frames as a JSON report, plus an optional two-channel TX loopback.

### Changed
- **Trace performance.** Active filters process new frames incrementally. Restbus builds its message list when open, and Pause holds the capture buffer in place.
- **Top menu bar.** Language selection uses a dropdown. Toolpacks, MCP and About & Open Source Licenses sit in the upper-right control group.
- **Theme switch** moved next to the language selector in the upper-right corner.
- **Receive/Transmit row controls.** Click to select, use the disclosure arrow or left/right keys to collapse or expand, and press Ctrl+A to select visible messages in the focused pane. Open an RX message in DBC Studio from its context menu.
- **RX and Bus Load indicators** refresh every 500 ms.

### Fixed
- **Connections dock:** The **Switch to TX** label in the Mode column now stays inside its button.
- **Transmit: smooth Count.** The Count column of periodic messages now updates every frame instead of jumping in steps.
- **Top bar: steady TX/s.** TX/s now refreshes every 500 ms, the same as RX/s.
- **Trace scrolling.** Pause keeps the current viewport, and scrolling back while recording disengages auto-scroll.
- **Connection indicators.** RX, TX and Load show zero when no CAN bus is connected.
- **Receive multi-selection.** Copy every selected valid frame to TX, paste multiple frame lines, or remove the selected rows from the live Receive list.
- **Middle-click navigation** is disabled so the mouse wheel button uses its default behavior.
- **Connections: deleting an active profile.** The bus disconnects before its profile is removed, including test simulators.
- **Connections: CANsub profiles.** Select CSS Electronics CANsub in the Connection Profile Editor and save a discovered or manually probed channel.
- **DBC editor: false bit-overlap warnings.** Multiplexed signals on different pages that share bits are no longer
  flagged as overlapping.
- **CANsub: no more false "Physical adapter lost" under high bus load.** A slowly answering device status
  endpoint no longer drops the connection while frames keep arriving; disconnect messages now include the cause.
- **CANsub on Windows** no longer disconnects with "os error 997" under sustained traffic.

## [0.1.0 build 38] — 2026-11-21

### Added
- **AI co-pilot (MCP server).** A built-in, read-only Model Context Protocol (MCP)
  server lets an assistant such as Claude Code read live bus data, traces, the loaded DBC, diagnostics, RE results
  and project history: 46 tools in 8 groups, including a UI co-pilot that can switch tabs, select messages, set the
  Trace filter and add signals to the Plotter. Off by default; start it from the `MCP` indicator in the status bar.
  The (i) button in the MCP panel lists every tool with a description.
- **Guided onboarding.** **Start Tour** walkthroughs and re-openable (i) info dialogs on Workspace, Receive / Transmit,
  Connections, Trace, Plotter, DBC Studio, Simulation and Cloud.
- **Getting Started panel** on Workspace: five steps (project → connection → why TX is locked → DBC → panels) with
  live progress, **Go** and **Details** buttons. It can be collapsed with ×; **Start Tour** stays available.
- **"Why can't I transmit?"** links next to the Listen-Only / TX-locked indicators explain Listen-Only, Arm Active,
  Panic Stop and clearing the Panic latch.
- **Update notifications.** NexusCAN checks GitHub Releases (at most once a day, can be turned off), shows a
  **build N ready** card, release notes and a link to the Releases page. Nothing is downloaded or installed.
  Manual check: **Help → Check for updates…**.
- **Version label** in the status bar (`v0.1.0 · build N`) with a **New update available** badge.
- **Changelog** in the app: **Help → Changelog…**.
- **UI Scale** (90 / 100 / 110 / 125 %) under the View menu.

### Changed
- **Top bar on high-DPI screens.** The three header rows keep a fixed height at every width (tested 1280–2560 px,
  e.g. 3200×2000 at 175 %). Labels collapse to icons and low-priority controls move into a `⋯` menu instead of
  wrapping. Panic Stop, TX mode and the backend status are never hidden. The tab strip scrolls with arrows.
- **One colour system.** Every colour comes from the dark / light theme tokens; Toolpacks, MCP, top bar,
  Workspace, project explorer, Connections and DBC Studio no longer use off-theme blue tones and follow the light
  theme correctly.
- Status indicators in Connections and Trace no longer animate.

### Fixed
- Top-bar buttons wrapped onto a second line on scaled displays.

### Security
- MCP server: `127.0.0.1` only, a fresh random token on every start, loopback `Host` / `Origin` check, every call
  audited in the Debug Console, SecurityAccess / Authentication data redacted. No MCP tool can transmit, arm a bus,
  run UDS services, flash or write files.
- Update check: only `github.com/kadirtunc/NexusCAN/releases` pages can be opened; the UI gets no general
  URL-opening permission.

### Developer
- `npm run lint:theme` gate (hard-coded colours may only decrease); CI release notes now include this changelog
  section and a **What's changed** commit list.
- CI stability: TX write-barrier and cycle-health tests no longer fail on paused macOS runners (production barrier
  bound unchanged at 250 ms); `nexus-hal` timing tests run one at a time in CI; Windows-safe temp paths in the MCP
  tests.

## [0.1.0 build 18] — 2026-11-20

### Changed
- NexusCloud removed from the public build (feature flag compiled off, View-menu toggle removed).

### Fixed
- Clean first start: no stale buses, Debug Console closed; About dialog follows the theme.

## [0.1.0 build 14] — 2026-11-20

First public build: CAN / CAN-FD analyzer with Receive / Transmit, Trace, Plotter, DBC Studio, Simulation,
UDS diagnostics workbench, Reverse Engineering and Flow Editor for Linux, Windows and macOS.
