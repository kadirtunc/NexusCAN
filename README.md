<div align="center">

# NexusCAN

**English** · [Türkçe](./README.tr.md)

**Open-source CAN / CAN-FD analyzer, UDS diagnostics workbench and reverse-engineering toolkit.**<br/>
Rust core · Tauri v2 desktop · zero-allocation hot path · 100% MIT.

[![GitHub stars](https://img.shields.io/github/stars/kadirtunc/NexusCAN?style=social)](https://github.com/kadirtunc/NexusCAN/stargazers)
[![Sponsor](https://img.shields.io/github/sponsors/kadirtunc?label=Sponsor&logo=githubsponsors&color=ea4aaa)](https://github.com/sponsors/kadirtunc)
[![License: MIT](https://img.shields.io/badge/license-MIT-0ea5e9)](./LICENSE)
![Rust](https://img.shields.io/badge/core-Rust-dea584?logo=rust&logoColor=white)
![Tauri v2](https://img.shields.io/badge/desktop-Tauri%20v2-24c8db?logo=tauri&logoColor=white)
![Status](https://img.shields.io/badge/status-v0.1%20preview-f59e0b)

<table>
<tr>
<td width="50%"><img src="docs/assets/rx_tx.png" alt="Receive view with live DBC decoding and changed-byte highlighting"/></td>
<td width="50%"><img src="docs/assets/ecu_graph_scan.gif" alt="Functional UDS scan: every ECU that answers appears around the tester, then one click opens it"/></td>
</tr>
<tr>
<td align="center"><sub><b>Bus analysis</b>: live DBC/KCD decoding, CAN-FD, multiplexers, changed-byte highlighting.</sub></td>
<td align="center"><sub><b>UDS diagnostics</b>: one functional request, four ECUs answer, the map grows around you.</sub></td>
</tr>
</table>

<sub>All screenshots are the real app on a virtual network (<code>vcan0</code> + <a href="tests/hil/ecusim">ecusim</a> ECUs + the built-in EV/BMS simulator), reproducible with the steps below.</sub>

</div>

---

## Why NexusCAN

Commercial CAN tools are powerful, expensive and closed. Open-source ones are great at sniffing frames, but stop where diagnostics begins. NexusCAN is a CAN analyzer first, with a diagnostics workbench built on the same core:

- **Fast where it matters.** An 80-byte `#[repr(C)]` frame, no heap allocation on the RX/TX path, and 60 Hz UI snapshots instead of one IPC message per frame.
- **Your database, fully understood.** A 3-stage `.dbc` / `.kcd` compiler: Intel and Motorola bit layouts, signed and IEEE-754 signals, cascaded multiplexers, CAN-FD 64-byte payloads, J1939 PGNs.
- **Safe by default.** Channels open **Listen-Only**. Transmitting needs an explicit, confirmed **Arm**, and **Stop All TX** is one click away on every screen.
- **Diagnostics you can see.** Discover the ECUs on the bus, put them on a map, click one, and every request, response, NRC and ISO-TP frame lines up underneath, each frame tagged by the backend with the exact transaction it belongs to.
- **Reverse engineering built in.** Bit-level toggle heatmaps, baseline → action diffs, a field classifier, signal correlation against OBD-II and an iterative value scan. Every signal you find can be saved straight to a DBC.
- **Real data or nothing.** Outside the clearly badged Demo mode, no view ever fabricates a value.

---

## Download

Ready-to-run builds for every push to `main` are on the **[Releases](https://github.com/kadirtunc/NexusCAN/releases)** page. They are published only after the full CI gate (clippy, Rust and frontend tests, Tauri build) has passed on all three operating systems.

| Platform | Files |
| :--- | :--- |
| Windows 10/11 x64 | `*_x64-setup.exe` (installer), `*.msi`, `*_x64_portable.exe` (no install needed) |
| Linux x86_64 | `*.AppImage` (`chmod +x` and run), `*.deb`, `*.rpm` |
| macOS (Apple Silicon) | `*_aarch64.dmg` |

Builds are not code-signed yet. On Windows, SmartScreen asks you to confirm ("Run anyway"). On macOS, run `xattr -cr /Applications/NexusCAN.app` once after copying the app. Every release ships a `SHA256SUMS.txt`.

---

### Kvaser USB on macOS

Kvaser USB adapters use the runtime-loaded [KvaserUSB driver](https://github.com/cliffrubio/macOS-CAN-Drivers/tree/main/KvaserUSB).
Install its dependencies with Homebrew, then build and install the library matching the app's CPU architecture.

```sh
brew install libusb pkg-config
git clone https://github.com/cliffrubio/macOS-CAN-Drivers.git
make -C macOS-CAN-Drivers/KvaserUSB
make -C macOS-CAN-Drivers/KvaserUSB install PREFIX="$(brew --prefix)"
```

NexusCAN searches `/opt/homebrew/lib/libKvaserUSB.dylib` and `/usr/local/lib/libKvaserUSB.dylib`.
In Connections, select the Kvaser family and the enumerated channel number, then set the bus bitrate and CAN FD settings.
Listen-Only requests hardware silent mode and requires firmware confirmation before the connection is accepted.
Vendor error-frame payloads are skipped, while controller state and TEC/REC are available through bus health.

A Leaf v3 has been verified to open in hardware Listen-Only mode at 500 kbit/s on Apple Silicon.
Live frame reception, transmission and CAN FD still need hardware validation.


## Tour

### Bus analysis

<img src="docs/assets/trace.png" alt="Chronological trace with decoded signals, an expanded cascaded-multiplexer frame and E2E fields" width="100%"/>

**Trace**: every frame decoded, including cascaded multiplexers and E2E counters/CRCs. Replay at any speed. Import and export `.trc` `.asc` `.blf` `.log` `.csv`, and import `.mf4`.

<table>
<tr>
<td width="50%"><img src="docs/assets/plotter.png" alt="Plotter with five live signals in compact split lanes"/></td>
<td width="50%"><img src="docs/assets/bit_matrix.png" alt="Bit matrix of a cascaded multiplexer message with master and sub-switch pages"/></td>
</tr>
<tr>
<td><b>Plotter</b>: live multi-lane plots on canvas, with cursors and plot-from-trace.</td>
<td><b>Bit Matrix</b>: Intel and Motorola layout with cascaded multiplexer pages (<code>SG_MUL_VAL_</code>).</td>
</tr>
<tr>
<td width="50%"><img src="docs/assets/simulation_live.gif" alt="Simulation panel generated from a DBC: gauges, trend plot and state badges moving with live bus data"/></td>
<td width="50%"><img src="docs/assets/light_theme.png" alt="Plotter in the light theme"/></td>
</tr>
<tr>
<td><b>Simulation panels</b>: gauges, LEDs, plots and sliders generated from a DBC and driven by the live bus.</td>
<td><b>Light theme</b>: every screen ships in dark and light.</td>
</tr>
</table>

<details>
<summary><b>More: Receive / Transmit, error frames, docks, MF4</b></summary>

- **Receive / Transmit** (top of this page): an overwrite view per ID with live decoding and cycle times. Send raw or signal-encoded frames once or periodically. Values are clamped to their DBC range. Right-click to add a TX draft, copy RX frames, add signals to Watch or open a message in DBC Studio.
- **Error frames**: shown as readable causes (bit, stuff, form, ACK, CRC, error-passive and bus-off). You can copy and paste frames as text lines.
- **Detachable Trace**: **Open in new window** while recording, then **Return to main window**. Pause keeps the viewport, and scrolling back turns off auto-scroll.
- **MF4 import**: **Trace → Open** loads raw CAN and CAN FD frames from ASAM MDF4, keeping channels, timing, flags and payload. The limit is 100,000 frames per import.
- **Connections dock** lists every bus with its adapter, mode and health. The **Debug console** shows categorized, rate-limited backend and UI events in a detachable window.

</details>

### DBC editor

<img src="docs/assets/dbc_editor.png" alt="DBC editor: message properties dialog with the drag-to-move bit layout and overlap verification" width="100%"/>

<table>
<tr>
<td width="50%"><img src="docs/assets/comm_matrix.png" alt="ECU communication matrix with TX/RX per message and signal"/></td>
<td width="50%"><img src="docs/assets/network_nodes.png" alt="Network nodes graph showing TX/RX links between ECUs"/></td>
</tr>
<tr>
<td><b>Communication Matrix</b>: click a cell to toggle TX/RX for a message or signal.</td>
<td><b>Network Nodes</b>: a graph of who sends what to whom.</td>
</tr>
</table>

Use **Edit DB** to edit messages, signals, ECUs and value tables, then **Save** or **Save As**. Drag a signal in the bit layout to move its start bit.

### Connections and hardware

<img src="docs/assets/connections.png" alt="Connection Profile Editor with the CSS Electronics CANsub driver selected" width="100%"/>

One profile editor covers SocketCAN, gs_usb / candleLight, SLCAN, PCAN-Basic, Kvaser, Vector XL, CSS Electronics CANsub and the `mock0` simulator. Every channel opens in **Listen-Only**.

<details>
<summary><b>More: CANsub</b></summary>

Connect **CSS Electronics [CANsub.2](https://www.csselectronics.com/products/can-fd-usb-interface-ethernet-cansub-2) / [CANsub.4](https://www.csselectronics.com/products/can-bus-interface-usb-ethernet-cansub-4)** over USB or Ethernet on Windows, macOS and Linux. Pick a device found via mDNS, or add one by host/IP and Device ID. The driver uses hardware timestamps and device-enforced Listen-Only. Panic Stop also clears the device's TX queue and periodic jobs.

`nexuscan cansub-selftest <host>` prints a JSON report with Listen-Only receive statistics, clock offset and error frames. It can also run an optional two-channel TX loopback test.

</details>

### Safety model

<img src="docs/assets/tx_control.png" alt="TX mode popover: Bus 2 in Listen-Only, Arm button, Stop All TX next to it" width="62%"/>

TX state is always visible. Arming a bus needs an explicit confirmation. **Stop All TX** cancels periodic jobs, disarms every bus and closes diagnostic taps. On `vcan0`, an independent raw-socket sniffer saw zero frames after Panic Stop in 1000 races.

<details>
<summary><b>More: fail-closed Listen-Only, honest adapters</b></summary>

- **Stop All TX** returns only after any write that already passed the TX gate has finished. The wait is bounded at 250 ms and reported if it runs over.
- **Fail-closed hardware Listen-Only (opt-in)**: *Require hardware Listen-Only* refuses to open a physical channel that offers only a software TX lock. A badge shows what each bus really has: hardware, software or virtual.
- **Honest adapters**: the SLCAN driver reads the adapter's reply to the listen-only command instead of assuming it worked. Virtual SocketCAN interfaces are detected from kernel facts, never from the interface name.

</details>

### UDS diagnostics workbench

<img src="docs/assets/ecu_graph.png" alt="ECU graph with four ECUs, the BMS selected and its identification read" width="100%"/>

**ECU Graph**: functional discovery (11-bit or 29-bit), automatic identification (VIN, part, serial, SW/HW), and DTC count and session per node.

<table>
<tr>
<td width="50%"><img src="docs/assets/traffic_dock.png" alt="Traffic dock with a multi-frame ReadDataByIdentifier expanded into its ISO-TP frames"/></td>
<td width="50%"><img src="docs/assets/flow_editor.png" alt="Flow Editor with a Start, ECU Flasher and End block"/></td>
</tr>
<tr>
<td><b>Traffic Dock</b>: each request is broken into its ISO-TP frames, with P2 / STmin timing checks.</td>
<td><b>Flow Editor</b>: visual blocks for UDS, flashing, logic and loops, with versioned flows.</td>
</tr>
<tr>
<td width="50%"><img src="docs/assets/did_inspector.png" alt="DID Inspector reading the ISO 14229-1 Annex C identification DIDs"/></td>
<td width="50%"><img src="docs/assets/uds_console.png" alt="UDS console decoding a VIN read"/></td>
</tr>
<tr>
<td><b>DID Inspector</b>: the full F180–F19F identification range, with honest NRCs.</td>
<td><b>UDS Console</b>: any service, physical or functional addressing.</td>
</tr>
</table>

<details>
<summary><b>More: discovery, DTCs, flashing, SecurityAccess, Workbench</b></summary>

- **Passive discovery** finds tester ↔ ECU pairs from traffic alone. It works under Listen-Only and survives Panic Stop. The **physical sweep** probes one request ID at a time through the gated TX path and stops on Panic Stop or disarm. It supports 11-bit, 29-bit and the ISO 15765-2 addressing formats.
- **DTC reports**: `0x19` report types with status-mask decoding, next to the classic `19 02` scanner.
- **ECU programming**: `34` / `36` / `37` flashing with a bootloader simulator and `vcan0` end-to-end tests. Nothing is erased or downloaded after a stop.
- **SecurityAccess**: seed/key profiles. Vendor `GenerateKeyEx` DLLs run in an isolated 32/64-bit helper process. External processes and HTTP services are also supported.
- **ECU registry**: vehicles, groups and ECUs stored in the project, with `.nexusecu.json` import and export.
- **Workbench**: ECUs as rows and bound blocks as columns. Each run is kept in an append-only run store.
- **Diagnostic Simulation**: instrument panels bound to UDS DIDs or OBD-II PIDs. They never poll until you press Run. OBD-II Mode 01 live PIDs are included.

</details>

### Reverse engineering

<table>
<tr>
<td width="50%"><img src="docs/assets/reverse_engineering.png" alt="Sniffer heatmap with the field classifier for 0x101"/></td>
<td width="50%"><img src="docs/assets/signal_inspector.png" alt="Signal Inspector plotting a 16-bit signed candidate from raw bits"/></td>
</tr>
<tr>
<td><b>Heatmap + field classifier</b>: per-bit toggle heat, with counters, checksums, flags and physical values detected automatically.</td>
<td><b>Signal Inspector</b>: drag across bits to plot a candidate signal live. This one is a motor speed found from raw bits.</td>
</tr>
</table>

Passive only, so nothing here transmits.

<details>
<summary><b>More: Baseline → Action, correlation, Value Scan, Save to DBC</b></summary>

- **Baseline → Action diff**: record a baseline while nothing happens, then an action while you press the button. Only the bits that moved stay highlighted, and counters and noise are muted. Press `M` to add a marker.
- **Field classifier**: detects constant bits, 2/4/8-bit counters, XOR8 / SUM8 / CRC8 SAE-J1850 / CRC8 AUTOSAR checksums, flags and physical values, with period and jitter per ID. CAN-FD rows cover all 512 bits, with zero dropped frames at 50,000 frames/s.
- **Correlation**: compares candidates against an OBD-II PID, your markers or another candidate. It sweeps every start bit × length × byte order × sign (about 6,200 candidates in about 0.1 s) and fits factor and offset. It finds lags up to ±500 ms.
- **Value Scan**: narrow down with *changed / unchanged / increased / decreased / increased by N / stable for T ms*. Undo goes back up to eight steps. It scans a million candidates in about 50 ms.
- **Save to DBC**: findings become drafts with provenance. *Apply to bus* loads them as `RE_found.dbc`, or you can export them or merge them into an existing DBC. Every generated DBC is re-parsed and verified bit for bit.

</details>

### AI co-pilot (MCP server)

A built-in [Model Context Protocol](https://modelcontextprotocol.io) server lets an assistant such as Claude Code read what the analyzer sees. You can ask things like *"Which IDs are the busiest on bus 0?"* or *"Summarise BMS_Status over the last 10 s"*. It is **off by default**: start it from the `MCP` indicator in the status bar.

```bash
claude mcp add --transport http nexuscan http://127.0.0.1:17800/mcp \
  --header "Authorization: Bearer <TOKEN>"
```

<details>
<summary><b>More: the 50 tools and the safety rules</b></summary>

| Group | Tools | What the assistant can do |
| :--- | :---: | :--- |
| Live | 9 | App and bus status, devices and drivers, live message table, live signal values and statistics, periodic TX list, recent trace window |
| Trace | 4 | List, summarise and query recordings, extract a signal as a time series |
| Database | 8 | Loaded DBC/KCD info, signal search, messages and ECUs, decode / encode a frame, parser diagnostics |
| Diagnostics | 4 | UDS session info, request/response conversation, ISO-TP frames, passive ECU discovery |
| Reverse engineering | 6 | Heatmap status, bit series, correlation, Value Scan results, generate a DBC draft |
| Workspace | 4 | Projects, trace comparison, Debug Console events |
| Runs & flows | 4 | Workbench run history, flow library |
| UI co-pilot | 11 | Read the UI state, switch tabs, select a message, set the Trace filter, add signals to the Plotter, create a Simulation panel from a DBC, import / export a Simulation panel (`.nexuspanel.json`, generators imported disabled), show a notification, ask you a yes/no question, request Active Bus approval |

**Safety.** MCP can request **Arm Active Bus** for one connected channel. Each request needs fresh approval in the desktop app, and the saved connection profile is preserved. MCP tools cannot transmit CAN frames, run UDS services, flash, compute seed/keys, start a replay or write files. The server binds to `127.0.0.1` only and requires a fresh random token on every start. It rejects non-loopback `Host`/`Origin`, logs every call to the Debug Console (category `MCP`) and redacts SecurityAccess / Authentication data. It stops when the main window closes.

</details>

---

## Try it in five minutes, no hardware needed

Linux with SocketCAN (`vcan` and `can-isotp` kernel modules), Rust and Node.js 20+.

```bash
git clone https://github.com/kadirtunc/NexusCAN.git && cd NexusCAN

# 1. Virtual CAN bus + four virtual UDS ECUs (generic, BMS, inverter, charger)
sudo ./scripts/setup_vcan.sh
sudo modprobe can-isotp
make -C tests/hil/ecusim
cd tests/hil/ecusim
./build/ecusim -i vcan0 -c config/manual.json           --req 0x7E0 --resp 0x7E8 --func 0x7DF &
./build/ecusim -i vcan0 -c config/manual-bms.json       --req 0x7E1 --resp 0x7E9 --func 0x7DF &
./build/ecusim -i vcan0 -c config/manual-inverter.json  --req 0x7E5 --resp 0x7ED --func 0x7DF &
./build/ecusim -i vcan0 -c config/manual-charger.json   --req 0x7E7 --resp 0x7EF --func 0x7DF &
cd ../../..

# 2. Backend and UI (both bind to 127.0.0.1; the UI fetches the bridge token locally)
cargo run --release -p nexus-hal --bin nexus_bridge &   # loopback only, per-run auth token
npm install && npm run dev        # open http://localhost:5173
```

Then: **Create project → Connections → Add Test Simulator (mock0)** for live EV / BMS traffic, add **SocketCAN `vcan0`**, arm it from the **TX** button (top right), and open **Diagnostics → ECU Graph → Scan Bus**.

> The desktop build (Tauri v2) shares the same UI and backend; installers for Windows, Linux and macOS are on the [Releases](https://github.com/kadirtunc/NexusCAN/releases) page (see [Download](#download)). The browser mode above is the path verified end-to-end against `vcan0`.

---

## Architecture

```mermaid
flowchart LR
    subgraph HW["CAN sources"]
        SC[SocketCAN<br/>can* / vcan*]
        SL[SLCAN<br/>serial / USB-CDC]
        GU[gs_usb / candleLight<br/>PCAN-Basic]
        MK[mock0 / mock1<br/>EV + BMS simulator]
        RP[Replay<br/>.blf .asc .trc .log]
    end
    subgraph Core["Rust backend"]
        HAL[nexus-hal<br/>RawCanFrame 80 B · TX gate]
        NET[nexus-netdb<br/>DBC/KCD compiler · codec]
        PRO[nexus-protocols<br/>ISO-TP · UDS client · discovery]
        ST[60 Hz StateTable]
    end
    UI[React HMI<br/>Tauri v2 IPC or local bridge]
    HW --> HAL --> ST --> UI
    HAL <--> PRO
    NET --> ST
    PRO -- conversation + tagged ISO-TP frames --> UI
```

| Crate | Responsibility |
|---|---|
| `nexus-core` | `RawCanFrame` (80 B, `Copy`, CAN-FD 64-byte payload), monotonic time |
| `nexus-hal` | Adapter drivers, Listen-Only / Arm / Panic TX gate, diag taps (passive discovery, sweep, DTC, flash), trace replay, 60 Hz pipeline, reverse-engineering analyzer, flow library and run store |
| `nexus-netdb` | 3-stage `.dbc` / `.kcd` compiler, Intel/Motorola/float/cascaded-mux extractor and TX encoder (with clamping), DBC writer and RE signal export |
| `nexus-protocols` | UDS client (P2/P2*, `0x78`, TesterPresent), functional ECU discovery, ISO-TP capture, seed/key providers |
| `nexus-protocols` (cont.) | SAE J1939: 29-bit id/PGN codec, BAM and CMDT transport reassembly, address claim, DM1/DM2; UDS flashing sequence |
| `nexus-seedkey-native` / `-host` | Out-of-process SecurityAccess key providers (vendor DLL/SO isolation, external process, HTTP) |
| `nexus-ecu-sim` | UDS ECU and bootloader simulator for HIL and flashing tests |
| `nexus-cli` | Headless agent (always Listen-Only) |

---

## Status

NexusCAN is a **v0.1 preview**. What is real today and what is next, without marketing. Every release is listed in [CHANGELOG.md](CHANGELOG.md) (also in the app under **Help → Changelog**).

| Area | Available | Next |
|---|---|---|
| Adapters | SocketCAN (Linux), SLCAN (serial, all OS), mock0/mock1 simulators, file replay; **gs_usb / candleLight in pure Rust** (`nusb`, no driver install), **PCAN-Basic** (runtime-loaded), and **[CANsub.2](https://www.csselectronics.com/products/can-fd-usb-interface-ethernet-cansub-2) / [CANsub.4](https://www.csselectronics.com/products/can-bus-interface-usb-ethernet-cansub-4)** | Hardware reports for gs_usb and PCAN on Windows / macOS, Kvaser, Vector XL |
| Safety | Listen-Only default (shown per bus as HW / SW / virtual), opt-in fail-closed hardware Listen-Only, confirmed Arm, Stop All TX that waits for in-flight writes, explicit Clear Panic, TX gate on every path | Hardware listen-only verified on every adapter family |
| Diagnostics | UDS client, ECU graph, passive discovery, physical sweep, traffic dock, DID / `0x19` DTC reports / console, OBD-II Mode 01, flashing (`34/36/37`), seed/key providers, ECU registry, Flow Editor, Workbench (single-cell runs), Diagnostic Simulation panels | Workbench queues and report export, multi-ECU procedures, ODX/CDD |
| Recording | Trace capture and replay, BLF/ASC/TRC/CSV/candump, ASAM MF4 import | Lossless backend recorder with triggers, ASAM MF4 export |
| Reverse engineering | Sniffer heatmap, baseline/action diff, field classifier, Signal Inspector, correlation search, save to DBC, Value Scan | Offline analysis of recorded logs, two-log diff, selective replay, active scanners (gated) |
| Protocols | UDS (ISO 14229), ISO-TP (ISO 15765-2 incl. addressing formats), SAE J1939 (PGN codec, BAM/CMDT transport, address claim, DM1/DM2) | J1939 UI, CANopen, XCP |
| Platforms | Linux (verified), browser mode; Windows, Linux and macOS (Apple Silicon) desktop builds published automatically from CI | Code signing / notarization, Intel macOS build |
| Experimental | NexusCloud client and headless agent: code in the repo, **disabled in release builds** | NexusCloud server preview, agent releases |

### Ecosystem roadmap (experimental)

- **NexusCloud** *(open source, self-hosted)* — team DBC library with semantic diffs, shared recordings, time-series replay.
- **NexusCAN Agent** — headless, always Listen-Only, reachable only through your own NexusCloud. Remote monitoring of test benches and vehicles, with no remote TX by design.

---

## Standing on the shoulders of giants

NexusCAN exists because these projects showed the way, or carry part of the load today:

- **[linux-can / can-utils](https://github.com/linux-can/can-utils)** and the SocketCAN maintainers, for making CAN a first-class network on Linux.
- **[SavvyCAN](https://github.com/collin80/SavvyCAN)** by Collin Kidder, for proving what an open, cross-platform CAN tool can be.
- **[driftregion/iso14229](https://github.com/driftregion/iso14229)** by Nick Kirkby: our entire virtual ECU network runs on it.
- **[`automotive`](https://github.com/I-CAN-hack/automotive)**: the ISO-TP / UDS framing under our UDS client.
- **[udsoncan](https://github.com/pylessard/python-udsoncan)** and **[can-isotp](https://github.com/pylessard/python-can-isotp)** by Pier-Yves Lessard: our independent reference client. Before NexusCAN trusts a virtual ECU, udsoncan has to agree with it.
- **[candleLight / gs_usb](https://github.com/candle-usb/candleLight_fw)**, for affordable open USB-CAN hardware.
- **[cantools](https://github.com/cantools/cantools)**, **[canmatrix](https://github.com/ebroecker/canmatrix)** and **[Kayak](https://github.com/dschanoeh/Kayak)**, for open network-description formats.
- **[PlotJuggler](https://github.com/facontidavide/PlotJuggler)**, for setting the bar on time-series visualization.
- **[Tauri](https://github.com/tauri-apps/tauri)**, **[Tokio](https://github.com/tokio-rs/tokio)**, **[Rhai](https://github.com/rhaiscript/rhai)**, **[React](https://github.com/facebook/react)** and the rest of the Rust and web ecosystem.

Special thanks to **[@emrylmzkk](https://github.com/emrylmzkk)** for supporting the project.

Full list with licenses: [ACKNOWLEDGMENTS.md](./ACKNOWLEDGMENTS.md).

---

## Contributing

Issues and pull requests are welcome, especially hardware reports (gs_usb, PCAN, Kvaser on Windows and macOS), protocol expertise (J1939, CANopen, ODX) and real-world traces.

NexusCAN is developed with AI-assisted pair programming (Claude Code). Protocol behaviour is verified against real traffic: SocketCAN `vcan0`, ISO-TP kernel sockets and the `ecusim` HIL test suite.

## Contact

If NexusCAN saves you time or money, consider **[sponsoring the project on GitHub](https://github.com/sponsors/kadirtunc)**: it directly funds hardware for testing (gs_usb, PCAN, Kvaser, real UDS ECUs) and development time.

For **job offers, sponsorship, collaboration or commercial support**, email **[kdrtnc35@gmail.com](mailto:kdrtnc35@gmail.com)**.

For bugs and feature requests, please open a [GitHub issue](https://github.com/kadirtunc/NexusCAN/issues) instead, so everyone can benefit from the answer. To report a security issue, see [SECURITY.md](./SECURITY.md).

## Star history

<a href="https://star-history.com/#kadirtunc/NexusCAN&Date">
  <img src="https://api.star-history.com/svg?repos=kadirtunc/NexusCAN&type=Date" alt="Star history chart" width="70%"/>
</a>

## License

[MIT](./LICENSE) © Kadir Tunç

<sub>NexusCAN is an independent open-source project and is not affiliated with or endorsed by Vector Informatik, PEAK-System, Kvaser, ETAS, Bosch or SAE International. Product names are trademarks of their respective owners.</sub>
