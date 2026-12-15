# ChargerWatch

Laptop charger and battery telemetry on the Windows taskbar — a small tray/strip companion in the spirit of [Wireless Battery](https://github.com/cngksy/wireless-battery), but oriented around your **charger**: how many watts are actually flowing, temperatures when the laptop exposes them, and power-draw spikes as they happen.

## What it shows

- **Taskbar strip** (bottom-right, above the taskbar): signed battery power (`+45.0W` charging / `-7.1W` discharging), battery %, and temperature when available. Click it (or the tray icon) to open the detail window; right-click the tray icon to Exit.
- **Detail window:** charging state, remaining/full/design capacity (mWh), battery health % (full-charge ÷ design), time-to-full / time-remaining estimate, learned or configured adapter wattage, temperature, recent power spikes, and a chart of the last 10 minutes with spike markers.
- **Alerts:** power-spike balloons (deviation from a rolling median, with cooldown and plug/unplug reset), fully-charged reminder, and a low-battery (≤20%) warning.
- **History:** last 24 h kept in memory (last 2 h persisted to `%LOCALAPPDATA%\ChargerWatch\history.json`).

Example, on the author's ASUS laptop it immediately surfaces the story the bare % hides: design capacity 50,014 mWh vs. full-charge 26,908 mWh (**54% health, 1,711 cycles**) at a 7.1 W idle discharge.

## Data sources & limitations

- **Charge rate / capacities:** WinRT `Windows.Devices.Power.Battery` aggregate report — battery-terminal power, not wall-socket draw. Percent/AC state from `GetSystemPowerStatus`. No admin rights needed.
- **Temperature:** Windows does not expose most laptop temperatures to user-mode apps. If [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) is running with its web server enabled (default `127.0.0.1:8085`), ChargerWatch reads battery/CPU/GPU temperatures from it (polled every 5 s, localhost only). Without it, temperature shows as unavailable.
- **Adapter wattage:** learned automatically as the peak charge rate seen; or set `"adapter_watts"` in settings (e.g. `100` for a USB-C PD charger, `180` for a barrel adapter).

## Settings

`%LOCALAPPDATA%\ChargerWatch\settings.json` (all optional, defaults shown):

```json
{ "adapter_watts": 0, "spike_threshold_w": 15.0, "notify_spikes": true }
```

`adapter_watts: 0` means auto-learn. Restart the app after editing.

## Build

Rust (MSVC toolchain, Windows 10/11):

```powershell
cargo test --locked
cargo build --release --locked
# .\target\release\charger-watch.exe
```

Single-instance tray app; no installer yet. Exit via tray right-click → Exit (settings, history, and the strip are cleaned up on exit).

## Roadmap

- WMI extras (`root\wmi` BatteryStatus/BatteryCycleCount) for voltage and cycle count where WinRT has none
- Longer history ranges and a temperature chart series
- Settings UI instead of the JSON file
- Optional taskbar-embedded strip (per-monitor, like Wireless Battery) instead of the floating strip
