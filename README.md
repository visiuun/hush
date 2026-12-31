<p align="center">
  <img src="docs/logo.png" width="96" alt="Hush logo">
</p>

<h1 align="center">Hush</h1>

<p align="center">
  Quiet, smart fan control for Windows. One small native app, no vendor bloat.<br>
  Curves, profiles, automation, calibration, a CLI and a JSON pipe for scripting.
</p>

<p align="center">
  <a href="https://github.com/visiuun/hush/releases/latest"><img alt="Download" src="https://img.shields.io/github/v/release/visiuun/hush?label=download&color=5eead4&labelColor=000"></a>
  <img alt="Windows 10/11 x64" src="https://img.shields.io/badge/windows-10%20%7C%2011%20x64-5eead4?labelColor=000">
  <img alt="Rust" src="https://img.shields.io/badge/rust-2024-5eead4?labelColor=000">
  <a href="LICENSE"><img alt="License: CC BY-NC 4.0" src="https://img.shields.io/badge/license-CC%20BY--NC%204.0-5eead4?labelColor=000"></a>
</p>

![Hush overview](docs/overview.png)

<table>
  <tr>
    <td><img src="docs/fans.png" alt="Fan curve editor"></td>
    <td><img src="docs/automation.png" alt="Automation rules"></td>
  </tr>
  <tr>
    <td align="center"><sub>Fans &amp; curves: drag points, live operating point, calibration</sub></td>
    <td align="center"><sub>Automation: switch profiles by app, fullscreen, time, idle or temperature</sub></td>
  </tr>
</table>

```text
> hush status
hush  profile Balanced (Default)

  CPU              54.1 °C
  CCD1             51.8 °C
  RTX 5070         41.0 °C
  Motherboard      34.0 °C

  CPU Fan          1012 rpm  ━━━━━━━━━───────  58 %  Curve    @ 55 °C
  Rear              788 rpm  ━━━━━━━─────────  41 %  Curve    @ 55 °C

> hush profile silent            # pin a profile
> hush set rear 70               # one fan at 70 %, on top of the profile
> hush boost 30                  # everything to 100 % for 30 s
> hush profile auto              # back to automatic
```

## Install

1. Download **`Hush-Setup-x.y.z.exe`** from [Releases](https://github.com/visiuun/hush/releases/latest) and run it.
2. That's it. The installer sets up everything Hush needs:
   - the [PawnIO](https://pawnio.eu) driver (signed; the same one LibreHardwareMonitor and FanControl use),
   - a logon task so Hush starts with Windows, elevated, without a UAC prompt,
   - the `hush` command on your `PATH`,
   - a Start menu shortcut.

Prefer no installer? Grab **`Hush-x.y.z-portable.zip`**, extract it anywhere and run `hush-app.exe`. On first launch it installs the PawnIO driver (downloaded from its official release) and registers the startup task by itself. You can turn that off in Settings.

> Windows SmartScreen may warn about an unknown publisher because the binaries aren't code-signed. Click *More info → Run anyway*, or build from source.

**Requirements:** Windows 10 1809+ or Windows 11, x64, and a desktop motherboard with a supported fan controller or a laptop Hush can drive (see [Hardware](#hardware)).

## Features

**Smart control.** Every fan runs its own pipeline, once a second:

| Step | What it does |
|---|---|
| Source | One or more sensors, mixed as *hottest* or *average* (default: hottest of CPU and GPU) |
| Smoothing | Exponential filter, so spiky CPU temperatures don't make fans hunt |
| Hysteresis | The temperature has to drop *n* °C before a fan slows down |
| Look-ahead | Rising temperatures are extrapolated a few seconds, so fans react before heat soaks in |
| Curve | Piecewise-linear, edited by dragging points on a graph |
| Zero-RPM / floor | Optional stop band with its own hysteresis, or a floor kept above the fan's measured stall point |
| Ramp limits | Separate %/s rates for speeding up and slowing down: fans fade instead of jumping |
| Kick-start | A stopped fan gets a short burst at its measured start duty |
| Writes | Registers are only written when the value changes (plus a reassert every 10 s) |

**Profiles.** *Silent*, *Balanced*, *Performance* and *Max* (every fan at 100 %, a permanent boost) out of the box. Each profile holds a mode per fan: BIOS, fixed duty, or a smart curve. Add, rename, copy and edit as many as you like.

**Automation.** Rules pick the profile, first match wins:

- **App running**: any of `game.exe, blender.exe, …`
- **Fullscreen app** in the foreground (games, video)
- **Schedule**: `23:00–07:00` (wraps midnight)
- **Idle** for *n* minutes
- **Temperature above** a threshold (released 3 °C below it)

Pinning a profile from the top bar, the tray or `hush profile <name>` overrides the rules until you go back to *Auto*.

**Coming from Fan Control?** Settings → Hardware → *Import Fan Control…* turns a Fan Control profile into a Hush one and shows what maps, and what it skips, before anything changes. It covers fixed speeds and graph curves on the motherboard's first fan controller and on NVIDIA cards.

**Calibration.** About 90 s per fan: Hush measures max RPM, the duty where the fan stalls and the duty it needs to start again. Curve floors and kick-starts then use the real numbers, and empty headers get detected and hidden. Pumps are only measured above their minimum, never stopped.

**Safety first.**

- **Critical temperature**: any CPU/GPU sensor at or above the limit (default 90 °C) sends every fan to 100 %. Graphics card fans only follow the GPU's own sensors here.
- **Lost sensors**: fans whose curve sensors disappear go to a failsafe duty.
- **Pumps never stop**: headers the board calls a pump (AIO_PUMP, Pump Fan), and any header you mark as one, have no zero RPM and stay above a minimum duty in every profile, override and calibration. The minimum starts at 40 %. Pumps differ, so set it to what yours allows in Fans & curves.
- **Stall detection**: a fan that should spin but reads 0 RPM raises an alert. On laptops driven through an EC config, Hush also hands the fans to the firmware for 3 seconds and takes control again, up to three times.
- **Lost controller**: if the fan controller stops answering (firmware or another tool can lock it), Hush sets it up again by itself. If that doesn't work, an alert says so and the fans keep their last speed while Hush keeps trying. After sleep, Modern Standby included, Hush takes control of the fans again. On laptops it also keeps checking that the firmware hasn't dropped manual control of a fan.
- **Exit, crash or panic**: every header is handed back to the BIOS Smart Fan configuration it had before. The original state is written to disk the moment a header is taken over, so even a hard kill or power loss can't leave you with a "manual" state as the new original.
- **Graphics card fans stay with their driver** unless you switch on NVIDIA fan control (experimental, Settings → Hardware). Then each GPU fan gets its own mode and curve, at 0 % or within the range the card allows (often 30–100 %). At 0 % the driver takes over and decides whether the fan stops. Hush runs them at full speed from 85 °C, and hands them back on pause, exit, a lost GPU temperature or a stall; after a crash, at the next start. Needs a single NVIDIA card, and no other GPU fan tool running.

**Light.** Native Rust, no runtime, no web view, no telemetry. The daemon idles at a fraction of a percent of CPU and stops rendering entirely while the window is hidden.

**Updates itself.** Hush asks GitHub for a newer release when it starts and once a day, and shows a banner when there is one. *Update now* downloads the new `hush-app.exe` and `hush.exe`, checks them against the SHA-256 GitHub publishes, swaps them in and restarts Hush (the fans go to the BIOS for those few seconds). Nothing installs without that click, and the check can be turned off in Settings → Updates. From a terminal: `hush update --check`, `hush update`.

**Little things.** OLED-black UI, or light, or following Windows (Settings → General → Theme), tray menu with profiles / boost / pause, rename and hide fans and sensors, 1–60 min history graphs, keyboard shortcuts `1`–`4` for the pages. Click the logo.

## Using Hush

### The window

![Settings](docs/settings.png)

| Page | |
|---|---|
| **Overview** | CPU, GPU and board temperatures, every fan with RPM, duty and mode, temperature and fan history (click a name above the chart to hide its line). Pick and order the large tiles in Settings → Overview tiles |
| **Fans & curves** | Pick a fan and a profile, set BIOS / Fixed / Curve, drag the curve, tune smoothing, hysteresis, look-ahead, ramps, zero-RPM; copy a curve to the fans you pick; calibrate; mark pumps; rename or hide |
| **Automation** | Base profile and rules |
| **Settings** | Theme, updates, startup, tray behaviour, update rate, critical temperature, failsafe duty, history length, hardware status, CLI |

The top bar always has the profile switcher (*Auto · Silent · Balanced · Performance · Max*), **Boost** (60 s at 100 %) and **Pause** (hand everything to the BIOS). Closing the window keeps Hush running in the tray.

### Command line

`hush.exe` talks to the running app and needs no admin rights. It starts Hush if it isn't running.

```text
hush                         open the window
hush status [--json] [-w]    temperatures, fans, profile (live with --watch)
hush profile                 list profiles
hush profile silent|auto     pin a profile / back to automatic
hush set fan2 60             fixed 60 %          (fan id, number, or the name you gave it)
hush set pump max            fixed 100 %
hush set pump bios           hand one header back to the BIOS
hush set fan7 performance    preset curve override
hush reset [fan]             clear overrides
hush boost 30 | off          all fans 100 % for 30 s
hush pause | resume          hand everything to the BIOS / take it back
hush calibrate all|fan2      measure fans (--cancel to stop)
hush automation on|off       rules on or off
hush startup on|off          start at logon (elevated task, no UAC prompt)
hush laptop [find|use|off]   nbfc-linux laptop fan config: status, search again, switch on, remove
hush update [--check]        install the latest release from GitHub (--check only looks)
hush start                   start in the tray
hush show [page]             open the window (overview, fans, automation, settings)
hush quit                    exit; every fan returns to BIOS control
hush raw '{"cmd":"status"}'  send a raw JSON request
```

Fans can be addressed as `fan2`, `2`, or by the name you gave them (`pump`, `rear`, even a prefix like `fro` for "Front").

### Scripting (JSON pipe)

Anything that can open a named pipe can drive Hush: send one JSON line to `\\.\pipe\hush`, read one JSON line back.

```json
{"cmd":"status"}
{"cmd":"profiles"}
{"cmd":"profile","name":"Silent"}
{"cmd":"profile","name":null}
{"cmd":"set","fan":"fan2","mode":{"kind":"fixed","duty":55}}
{"cmd":"set","fan":"pump","mode":{"kind":"bios"}}
{"cmd":"reset","fan":null}
{"cmd":"boost","seconds":45}
{"cmd":"pause","on":true}
{"cmd":"automation","on":false}
{"cmd":"calibrate","fans":["all"]}
{"cmd":"show","page":"fans"}
{"cmd":"laptop","action":"use"}
{"cmd":"update","install":false}
{"cmd":"quit"}
```

Replies look like `{"ok":true,"message":"…","data":{…}}`. `status` returns every sensor, fan (RPM, duty, target, mode, source temperature, stall flag), the active profile and why it's active.

<details>
<summary>PowerShell</summary>

```powershell
function Hush($req) {
    $pipe = New-Object System.IO.Pipes.NamedPipeClientStream('.', 'hush', 'InOut')
    $pipe.Connect(2000)
    $w = New-Object System.IO.StreamWriter($pipe); $w.AutoFlush = $true
    $w.WriteLine(($req | ConvertTo-Json -Compress -Depth 5))
    $r = (New-Object System.IO.StreamReader($pipe)).ReadLine() | ConvertFrom-Json
    $pipe.Dispose(); $r
}

Hush @{ cmd = 'profile'; name = 'Silent' }
(Hush @{ cmd = 'status' }).data.fans | Format-Table name, rpm, duty, mode
```
</details>

<details>
<summary>Python</summary>

```python
import json

def hush(**req):
    with open(r"\\.\pipe\hush", "r+b", buffering=0) as p:
        p.write((json.dumps(req) + "\n").encode())
        return json.loads(p.readline())

hush(cmd="boost", seconds=30)
cpu = next(s for s in hush(cmd="status")["data"]["sensors"] if s["id"] == "cpu")
print(cpu["value"])
```
</details>

<details>
<summary>AutoHotkey v2</summary>

```autohotkey
; Win+F12 → toggle the Max profile
#F12:: {
    static on := false
    on := !on
    Run 'hush profile ' (on ? 'max' : 'auto'),, 'Hide'
}
```
</details>

Stream Deck, Home Assistant agents, game launchers, batch files: anything that can run `hush …` or open the pipe works.

## Hardware

Hush talks to the motherboard's Super I/O chip, the part that actually drives the fan headers.

| Controller | Found on | Status |
|---|---|---|
| Nuvoton NCT6779D, NCT6791D, NCT6792D, NCT6793D, NCT6795D, NCT6796D(-R), NCT6797D, NCT6798D, NCT6799D | ASUS, ASRock, Biostar, some MSI / Gigabyte | ✅ Tested on NCT6796D-R (ASRock B550) |
| Nuvoton NCT6701D | ASUS 800-series (AM5) | ✅ Tested on ROG STRIX B850-A GAMING WIFI ([#3](https://github.com/visiuun/hush/issues/3)): fans, 4 board temperatures. On that board the headers are named (CHA_FAN1, CPU_FAN, …) and CPU_OPT is shown as linked to CPU_FAN, as the board does it |
| Nuvoton NCT6683D, NCT6686D, NCT6687D | MSI (300 – 700 series) | Supported, feedback welcome |
| Nuvoton NCT6687D-R | MSI 800 series | Monitoring only for now |
| ITE IT8613E, IT8620E, IT8625E, IT8628E, IT8631E, IT8638E, IT8655E, IT8665E, IT8686E, IT8688E, IT8689E, IT8696E, IT8721F, IT8728F, IT8772E, IT8792E, IT87952E | Gigabyte, many OEM boards | Supported, feedback welcome |

| Sensors | |
|---|---|
| AMD Ryzen (Zen 1 – Zen 5) | Tctl and per-CCD temperatures ✅ tested on Zen 3 and Zen 5 (Ryzen 5 9600X) |
| Intel Core (Nehalem and newer) | Package temperature |
| NVIDIA GPUs | Temperature, power, load (NVML) ✅ tested. Fan control is off by default: Settings → Hardware → NVIDIA fan control |
| AMD / Intel GPUs | Temperature (WDDM, same as Task Manager) |
| Motherboard | Whatever the Super I/O exposes (board, socket, chipset, VRM, …) |
| SSDs | Temperature of NVMe and SATA SSDs, read through Windows every 5 s (2–60 s in Settings) ✅ tested. Hard disks are left alone so they can spin down |
| DDR5 modules | Off by default: Settings → Hardware → DDR5 temperatures. AMD boards only. The readings were tested on a ROG STRIX B850-A by [DejikoRU](https://github.com/visiuun/hush/issues/3) |

### Laptops

Laptop and mini PC fans often use an embedded controller (EC). Hush can control them through a model-specific EC config or a supported firmware interface.

> **Status:** ✅ tested on an **ASUS Zenbook 14 (UM3406KA)** and an **HP ENVY x360 15-eu0xxx** (board 888A, reported in [#1](https://github.com/visiuun/hush/issues/1)). Every other laptop, including other ASUS models (ROG / TUF fan curves) and every other brand through NBFC configs, is **untested and might not work**. If you try it, please [open an issue](https://github.com/visiuun/hush/issues/new/choose) with what happened and `hush status --json`.

| Model | How | What you get |
|---|---|---|
| **ASUS** (Zenbook, Vivobook, ROG, TUF) | ASUS's own firmware interface (`ATKACPI`, installed with MyASUS / Armoury Crate or Windows Update), nothing to set up | Fan RPM and EC temperatures on every model. Full curves on models with custom fan curves (most ROG / TUF, some Zenbook / Vivobook). Everywhere else (Zenbook 14 UM3406, for one) Hush profiles switch the firmware fan mode: *Silent* → Whisper, *Balanced* → Standard, *Performance* → Performance, and automation rules switch it for you. *Max*, Boost and the critical-temperature failsafe also flip the firmware's force-full-speed switch where it has one. Variable fan speeds aren't reachable on these models: the firmware only exposes them to the BIOS |
| **HP ENVY x360 Convertible 15-eu0xxx** ✅ | A config that ships with Hush ([`assets/laptops`](assets/laptops)) | Both fans: curves, zero RPM, real RPM and calibration |
| **CHUWI AuBox mini PC, Ryzen 7 8745HS** | [Bundled EC config](assets/laptops/CHUWI%20AuBox%208745HS.json) or experimental IP3 WMI | One CPU fan. [DejikoRU tested](https://github.com/visiuun/hush/issues/2) fixed duty, stop, restart and BIOS handoff on BIOS 1.13 |
| **Any other laptop** (Acer, HP, Lenovo, Dell, MSI, Clevo, …), untested | A [NoteBook FanControl](https://github.com/nbfc-linux/nbfc-linux/tree/main/share/nbfc/configs) model config | Full control of every fan the config describes |

For the config routes Hush finds the config itself. On a laptop where it has no fan speed control, it first checks the configs that ship with Hush (tested on that model, matched offline), then downloads the [nbfc-linux config index](https://github.com/nbfc-linux/nbfc-linux/tree/main/share/nbfc/configs) (300+ models) once in the background and matches your model locally, so the model name never leaves your machine. Only an exact match counts (the SMBIOS product name, or an entry in nbfc-linux's alias list): a config for a merely similar model writes the wrong EC registers. A match shows up in **Settings → Hardware** with a **Use it** button, and in `hush laptop`. It's never switched on by itself, because writing the wrong EC registers is risky. A search with no match is repeated after a week; `hush laptop find` searches right away.

You can also pick a config by hand: save it as `%ProgramData%\Hush\laptop.json` and restart Hush. Settings → Hardware shows the model it loaded and warns if the config was made for a different one. EC speed values aren't RPM, so these fans show duty only and skip calibration, unless the config says where the RPM is. Hush reads an extra `HushRpm` field per fan (NBFC ignores it): `{ "Register": 149, "Divide": 491520 }` means RPM = 491520 / value (the register holds the tach period), `{ "Multiply": 1 }` means RPM = value × 1. `Register` defaults to the fan's `ReadRegister`, `Words` to `ReadWriteWords`. Check the numbers against another tool before trusting them. Use a config for your exact model: the wrong one writes the wrong EC registers. Configs that drive fans through ACPI methods or Lua scripts aren't supported.

**16-bit RPM.** For a tachometer with the high byte first, use `"HushRpm": { "Register": 53, "Words": true, "BigEndian": true, "Multiply": 1 }`. Hush reads the two consecutive bytes in that order, so `10 8F` in hex gives 4,239 RPM. Words default to little-endian. This setting only affects the RPM reading. Fan commands and reset values keep their original width and byte order.

**CHUWI AuBox 8745HS.** Hush checks the manufacturer, product and processor offline even without a battery. Choose **Settings → Hardware → Use it** for EC control. If you already use the config from issue #2, Hush leaves it alone. To enable full RPM readings, quit Hush, replace the existing `HushRpm` block with the one above and restart. The original config measured only the high byte. The full reading still needs confirmation on hardware. The EC percentage estimates relative fan speed. The reporter saw brief spikes at 5% and near stop, with 7% the lowest verified stable nonzero setting. The full 0–100% range remains available.

To try **experimental IP3 WMI** on that AuBox, quit Hush, set the top-level `"HushBackend": "IP3"` in the AuBox `laptop.json` and restart. Set it back to `"EC"` to revert. IP3 uses the firmware's `PowerSwitchInterface` for fan 1 and CPU temperature, with no direct EC fallback. RPM comes from the firmware. Duty shows the last accepted command, or zero while the BIOS is in charge. The reporter tested the firmware methods independently. Up to 1.5.1 Hush took every accepted command for a failure; that is fixed in 1.6.0 and still needs a hardware test.

On exit or pause, Hush asks the firmware to resume fan control. After an interrupted run, Hush attempts to restore control at the next start. Don't run Hush next to another laptop fan tool (Armoury Crate fan control, G-Helper, NBFC, OMEN Gaming Hub, Lenovo Vantage, …).

Not supported: prebuilt OEM desktops (Dell, HP, Lenovo) with a proprietary fan controller, and laptops that are neither ASUS nor covered by an NBFC config. On some recent Gigabyte boards the second ITE chip is supervised by a Gigabyte EC that can override manual control on its headers.

If your board isn't detected, open **Settings → Hardware**: it says which chip was found and why it was rejected. Please [open an issue](https://github.com/visiuun/hush/issues/new/choose) with that line and `hush status --json`.

Hush shares the hardware bus politely (the standard `Access_ISABUS` / `Access_PCI` mutexes), so HWiNFO, LibreHardwareMonitor and friends can run alongside it. Don't run two *fan controllers* at once (Hush plus FanControl, Armoury Crate, A-Tuning, MSI Center, SIV, …): they will fight over the same registers.

## How it fits together

```text
hush-app.exe  (elevated, tray + window)
 ├─ engine thread    sensors → per-fan pipeline → register writes, once per tick
 ├─ hardware hub     PawnIO modules: LpcIO (Super I/O), AMDFamily17 / IntelMSR (CPU), SmbusPIIX4 (DDR5, opt-in); NVML / WDDM (GPU)
 ├─ automation       pinned profile → first matching rule → base profile
 └─ pipe server      \\.\pipe\hush  ←  hush.exe, scripts, Stream Deck, …
```

Hush never loads a generic "read/write any port" driver. PawnIO only runs small signed modules that whitelist exactly what they may touch, unlike WinRing0, which is flagged by Defender for good reason.

## Files

| | |
|---|---|
| Config | `%APPDATA%\Hush\config.json` (written atomically) |
| Log | `%APPDATA%\Hush\hush.log` |
| BIOS fan state (only while Hush controls a header) | `%ProgramData%\Hush\bios-fan-state.json` |
| Startup | Task Scheduler → `Hush Fan Control` |

## Uninstall

*Settings → Apps → Hush → Uninstall* (or `unins000.exe` in the install folder). Fans go back to BIOS control, the startup task and the `PATH` entry are removed. Your config stays in `%APPDATA%\Hush`; delete it if you want a clean slate. PawnIO is left installed because other tools may use it; remove it from *Apps* if you don't need it.

Portable: `hush quit`, `hush startup off`, delete the folder.

## Building from source

```powershell
# Rust stable (x86_64-pc-windows-msvc)
git clone https://github.com/visiuun/hush
cd hush
cargo build --release          # target\release\hush-app.exe + hush.exe

# Installer + portable zip into .\dist (needs Inno Setup 6: winget install JRSoftware.InnoSetup)
powershell -ExecutionPolicy Bypass -File scripts\release.ps1
```

The C runtime is linked statically (`.cargo/config.toml`), so the binaries run on a clean Windows install without any redistributables.

| Path | |
|---|---|
| `src/hw/` | Hardware: PawnIO client, Nuvoton / ITE drivers, CPU and GPU sensors |
| `src/engine.rs` | Control loop, curves, calibration, safety |
| `src/automation.rs` | Rule evaluation |
| `src/ipc.rs` | Named-pipe protocol |
| `src/main.rs` | `hush` CLI |
| `src/app/` | `hush-app`: window, tray, custom widgets and graphs (egui) |
| `installer/` | Inno Setup script |

## Credits

- [PawnIO](https://pawnio.eu) by namazso: the driver and the signed modules in `assets/pawnio` (LGPL-2.1, see `assets/pawnio/COPYING`).
- [DejikoRU](https://github.com/DejikoRU) contributed and tested the HP ENVY x360 15-eu0xxx and CHUWI AuBox 8745HS configs, documented the AuBox IP3 firmware interface, and worked out the NCT6701D and Zen 5 CCD support on a ROG STRIX B850-A. The SSD and DDR5 temperatures, NVIDIA fan control, the setup page and the Fan Control import are based on their patches.
- Fan header and temperature names for about 1,150 motherboards come from LibreHardwareMonitor ([`assets/boards/lhm.json`](assets/boards/lhm.json), MPL-2.0, regenerated with `scripts/lhm_boards.py`). They are display names only. A weekly workflow checks LibreHardwareMonitor for changes and opens an issue for review; once merged, Hush downloads the new list within a day (with update checks on) and uses it from the next start.
- Register maps for the Super I/O chips are based on the research in [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) and the Linux `nct6775`, `nct6683` and `it87` drivers.
- Built with [egui](https://github.com/emilk/egui), [tray-icon](https://github.com/tauri-apps/tray-icon), [nvml-wrapper](https://github.com/rust-nvml/nvml-wrapper) and [windows-rs](https://github.com/microsoft/windows-rs).

## License

Hush is © 2026 visiuun, released under [CC BY-NC 4.0](LICENSE).

You're free to use, share, modify and build on it, **as long as you credit "Hush by visiuun" with a link to this repository** and **don't use it commercially**. For commercial use, ask first.
