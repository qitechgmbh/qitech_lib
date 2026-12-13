<p align="center">
  <img src="docs/readme/header.png" alt="QiTech Framework: direct electronics control from any PC, no PLC required" width="100%">
</p>

<h1 align="center">Next-Gen Machine Software</h1>

<p align="center">
  <a href="https://github.com/qitechgmbh/control/stargazers"><img src="https://img.shields.io/badge/framework%20stars-300%2B-FFB600?style=flat" alt="QiTech Framework stars: 300+"></a>
  <a href="https://www.youtube.com/@qitechde"><img src="https://img.shields.io/badge/youtube%20views-5M%2B-e36209?style=flat" alt="5M+ YouTube views"></a>
  <img src="https://img.shields.io/badge/machines-100%2B%20in%20field-e36209?style=flat" alt="100+ machines in the field">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-LGPL-2da44e?style=flat" alt="License: LGPL"></a>
</p>

<p align="center">
  <b>Realtime up to 80 µs · Free &amp; Open Source · Linux &amp; Rust · Vendor Independent</b>
</p>

<p align="center">
  <a href="#architecture">Architecture</a> ·
  <a href="#use-cases">Use cases</a> ·
  <a href="#qitech-library-repo-overview-crates-quick-start">QiTech Library Repo Overview</a> ·
  <a href="https://github.com/qitechgmbh/qitech_lib/wiki">Wiki Library</a>
</p>

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="https://youtu.be/r_BWuO5jOdU"><img src="docs/readme/video-wago-overview.jpg" alt="Overview: software and company"></a><br>
      <b><a href="https://youtu.be/r_BWuO5jOdU">Overview: software and company</a></b><br>
      <sub>Framework explainer and use cases, with WAGO</sub>
    </td>
    <td width="50%" valign="top">
      <a href="https://youtu.be/cj_RBrrf20A"><img src="docs/readme/video-pilz-safety.jpg" alt="Overview: safety and testing"></a><br>
      <b><a href="https://youtu.be/cj_RBrrf20A">Overview: safety and testing</a></b><br>
      <sub>Full line demo and machine safety, with PILZ</sub>
    </td>
  </tr>
</table>

## Architecture

<p align="center">
  <img src="docs/readme/architecture.png" alt="QiTech Framework architecture: qitech_control, qitech_core and qitech_lib, two use cases, on top of I/O modules from any vendor" width="100%">
</p>

Our framework is modular. This repo, QiTech Library, is the bottom layer: production-tested drivers for industrial electronics. Our own [QiTech machines](https://www.youtube.com/watch?v=-oit9mrCWc4) run [`qitech_control`](https://github.com/qitechgmbh/control). You can clone this or give it to your agents as a reference.

**Use case A: Clone everything**<br>
For your machines, put your UI and business logic in your own repo, for example `companyxy_control`, on top of [`qitech_core`](https://github.com/qitechgmbh/qitech_framework) (legacy name: `qitech_framework`).

**Use case B: Drivers only**<br>
Use only [`qitech_lib`](https://github.com/qitechgmbh/qitech_lib) for direct electronics control, as a drop-in replacement for your PLC. Start here for use case B.

<p align="center">In the videos we show the library hands-on, with a detailed look at the TUI.</p>

<table>
  <tr>
    <td width="50%" valign="top">
            <a href="https://youtu.be/KwC9g2Vn_Lc"><img src="docs/readme/video-library-explainer.jpg" alt="QiTech Library explained"></a><br>
      <b><a href="https://youtu.be/KwC9g2Vn_Lc">QiTech Library explained</a></b><br>
      <sub>Open source EtherCAT from a mini PC to WAGO, Beckhoff, PILZ</sub>
    </td>
    <td width="50%" valign="top">
      <a href="https://youtu.be/J2gglHAIqac"><img src="docs/readme/video-why-ethercat.jpg" alt="Why EtherCAT?"></a><br>
      <b><a href="https://youtu.be/J2gglHAIqac">Why EtherCAT?</a></b><br>
      <sub>Fieldbus basics, protocol comparison, Rust in practice</sub>
    </td>
  </tr>
</table>

---

## Use cases

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="https://www.youtube.com/watch?v=qS72euexgFE"><img src="docs/readme/usecase-bottlecap-sorter.jpg" alt="AI image recognition + automation"></a><br>
      <b><a href="https://www.youtube.com/watch?v=qS72euexgFE">AI image recognition + automation</a></b><br>
      <sub>Camera, AI model and EtherCAT I/O in one machine</sub>
    </td>
    <td width="50%" valign="top">
      <a href="https://www.youtube.com/watch?v=-oit9mrCWc4"><img src="docs/readme/usecase-filament-line.jpg" alt="Full QiTech extrusion line"></a><br>
      <b><a href="https://www.youtube.com/watch?v=-oit9mrCWc4">Full QiTech extrusion line</a></b><br>
      <sub>Extruder, cooling, laser and winder in one UI</sub>
    </td>
  </tr>
</table>

---

## QiTech Library repo: Overview, Crates, Quick start

`qitech_lib` talks directly to industrial I/O modules from any Linux PC. Plug a network cable into an EtherCAT coupler, and your Rust program reads inputs and drives outputs. No PLC, no vendor IDE, no runtime license.

Clone it, or give it to your agents as a reference.

### Crates

| Crate | What it does |
|---|---|
| `qitech_lib_ethercat_hal` | EtherCAT master in its own thread (Init → PreOp → Op), lock-free cyclic data exchange, distributed clocks, CoE/SDO configuration, bus diagnostics. Built on [ethercrab](https://github.com/qitechgmbh/ethercrab-dc), with io_uring on Linux. |
| `qitech_lib_ethercat_hal_devices` | Drivers for each terminal. Your code talks to them through hardware-agnostic traits such as `DigitalOutputDevice` or `AnalogInputDevice`, so swapping a Beckhoff card for a WAGO card is a one-line change. |
| `qitech_lib_ethercat_hal_derive` | Derive macros that generate PDO encoding and decoding for new drivers. |
| `qitech_lib_units` | Typed physical quantities (`Length`, `Velocity`, `Mass`, …) on `uom`. Units are checked at compile time. |
| `qitech_lib_xtrem` | GRAM XTREM / XTREM-S weighing modules over UDP: discovery, polling, streaming, tare and zero. |
| `qitech_lib_common` | Shared async runtime and helpers. |

The root crate `qitech_lib` re-exports them as `qitech_lib::ethercat_hal`, `qitech_lib::units` and so on.

### Quick start

You need Linux, a stable Rust toolchain, and a free Ethernet port connected to an EtherCAT coupler (for example a Beckhoff EK1100).

```bash
git clone https://github.com/qitechgmbh/qitech_lib
cd qitech_lib

# which interfaces have an EtherCAT bus attached?
cargo run --example discovery

# blink the four LEDs of an EL2004
cargo run --example el2004_minimal -- eth0
```

`cargo run` asks for `sudo` once. The runner in `bin/run-linux` grants the binary raw-socket and real-time capabilities with `setcap`, so the program itself runs without root.

The core of `el2004_minimal`:

```rust
let interface = std::env::args().nth(1).expect("No interface name given");
let mut eth_control = init_ethercat(&interface, None);
eth_control.change_state(EtherCATState::PreOp, TIMEOUT)?;
eth_control.change_state(EtherCATState::Op, TIMEOUT)?;

let subdevices = eth_control.try_get_subdevices_vec_sync()?;
let mut el2004 = EL2004::new();

for iter in 0.. {
    for i in 0..el2004.get_port_count() {
        el2004.set_output(i, iter % el2004.get_port_count() == i);
    }

    if let Some(outputs) = eth_control.write_outputs() {
        for sd in &subdevices {
            if EL2004::identity().matches(sd) {
                el2004.output(&mut outputs.view_bits_mut::<Lsb0>()[sd.start_rx..sd.end_rx])?;
            }
        }
    }

    eth_control.send_outputs();
    std::thread::sleep(Duration::from_millis(50));
}
```

Use it in your own crate as a git dependency. The API is not stable yet, so pin a revision:

```toml
[dependencies]
qitech_lib = { git = "https://github.com/qitechgmbh/qitech_lib", rev = "<commit>" }
```

### Examples

All examples in `examples/` except `discovery` take the network interface as their first argument: `cargo run --example <name> -- <interface>`.

| Example | Shows |
|---|---|
| `discovery` | lists interfaces and finds the one with an EtherCAT bus |
| `first` | connects to the bus and lists every terminal it finds |
| `read_info` | reads the QiTech machine identification (vendor, machine, serial, role) from each terminal's EEPROM, including WAGO slot modules |
| `el1002_minimal`, `el2004_minimal` | digital inputs and outputs on Beckhoff terminals |
| `el3021_minimal`, `el4008_minimal` | analog input and output |
| `el4732_minimal` | analog output with oversampling |
| `el1259_minimal`, `el1259_cascade_leds` | timestamped I/O |
| `750_531_minimal`, `750_1506_minimal`, `750_455_minimal`, `750_554_minimal` | WAGO 750 modules behind a 750-354 coupler |
| `rt` | real-time setup: distributed clocks, RT priority, isolated CPU core, cycle-time logging |
| `discover` in `qitech_lib_xtrem` | finds GRAM XTREM scales on the network: `cargo run -p qitech_lib_xtrem --example discover` |

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="https://youtu.be/nonZPK37f5U"><img src="docs/readme/video-architecture.jpg" alt="Software architecture of the QiTech EtherCAT automation framework"></a><br>
      <b><a href="https://youtu.be/nonZPK37f5U">Software architecture walkthrough</a></b><br>
      <sub>How the EtherCAT automation framework is built (German)</sub>
    </td>
    <td width="50%" valign="top">
      <a href="https://youtu.be/KU7wvOxqrDU"><img src="docs/readme/video-cycle-time.jpg" alt="Reducing cycle time with new Beckhoff terminals"></a><br>
      <b><a href="https://youtu.be/KU7wvOxqrDU">Reducing cycle time with new terminals</a></b><br>
      <sub>New Beckhoff terminals and drivers in practice (German)</sub>
    </td>
  </tr>
</table>

## Documentation

**[Full QiTech Library documentation in our wiki](https://github.com/qitechgmbh/qitech_lib/wiki)**<br>
Architecture of the EtherCAT master, application guide, writing drivers, device pages (EL4732, EL6021, EL70x1 steppers, WAGO 750) and the XTREM protocol.

## Supported hardware

<table>
  <tr><th><sub>Beckhoff</sub></th><th><sub>Terminals</sub></th><th><sub>WAGO</sub></th><th><sub>Modules</sub></th></tr>
  <tr><td><sub>Coupler, power</sub></td><td><sub>EK1100, EL9505</sub></td><td><sub>Coupler</sub></td><td><sub>750-354 + slot modules</sub></td></tr>
  <tr><td><sub>Digital input</sub></td><td><sub>EL1002, EL1008, EL1124</sub></td><td><sub>Digital input</sub></td><td><sub>750-402, 750-430</sub></td></tr>
  <tr><td><sub>Digital output</sub></td><td><sub>EL2002, EL2004, EL2008, EL2024, EL2809</sub></td><td><sub>Digital output</sub></td><td><sub>750-501, 750-530, 750-531</sub></td></tr>
  <tr><td><sub>Digital I/O box</sub></td><td><sub>EP2339-0021</sub></td><td><sub>Digital I/O</sub></td><td><sub>750-1506, IP20 EC DI8/DO8</sub></td></tr>
  <tr><td><sub>Relay</sub></td><td><sub>EL2634</sub></td><td><sub>Analog input</sub></td><td><sub>750-455</sub></td></tr>
  <tr><td><sub>Timestamp I/O</sub></td><td><sub>EL1259</sub></td><td><sub>Temperature</sub></td><td><sub>750-460</sub></td></tr>
  <tr><td><sub>Pulse train</sub></td><td><sub>EL2521, EL2522</sub></td><td><sub>Analog output</sub></td><td><sub>750-554</sub></td></tr>
  <tr><td><sub>Analog input</sub></td><td><sub>EL3001, EL3021, EL3024, EL3062-0030</sub></td><td><sub>Serial</sub></td><td><sub>750-652</sub></td></tr>
  <tr><td><sub>Temperature</sub></td><td><sub>EL3204</sub></td><td><sub>Stepper</sub></td><td><sub>750-671, 750-672</sub></td></tr>
  <tr><td><sub>Analog output</sub></td><td><sub>EL4002, EL4008, EL4732</sub></td><td></td><td></td></tr>
  <tr><td><sub>Encoder</sub></td><td><sub>EL5152</sub></td><td></td><td></td></tr>
  <tr><td><sub>Serial RS422/485</sub></td><td><sub>EL6021</sub></td><td></td><td></td></tr>
  <tr><td><sub>Stepper motor</sub></td><td><sub>EL7031, EL7031-0030, EL7041-0052, EL7037</sub></td><td></td><td></td></tr>
</table>

Your terminal is missing? Most drivers are under 100 lines. See [Writing device drivers](https://github.com/qitechgmbh/qitech_lib/wiki/Device-Drivers) in the wiki.

## Contributing

Issues and pull requests are welcome. New terminal driver, a bug report from your bus, better docs: all of it counts. Questions or ideas? [Open an issue](https://github.com/qitechgmbh/qitech_lib/issues).

## Paid add-on modules

<table>
  <tr>
    <th width="50%">CRA: Cyber Resilience Act</th>
    <th width="50%">Functional Safety</th>
  </tr>
  <tr>
    <td valign="top">
      We are building paid CRA services: compliance work for machine builders who run QiTech.<br><br>
      We are also working on TÜV-verified, compliant update modules with public key infrastructure, admin roles and 2FA for all machines. This matters most if you ship many machines into the EU.
    </td>
    <td valign="top">
      QiTech Framework and this library do not run safety logic. Safety comes from autonomous safety modules from WAGO or Beckhoff, or from external PILZ safety PLCs.<br><br>
      We are building <code>qitech_safety_lib</code>: drivers and diagnostics for all safety modules. It will be source-available under a commercial license.
    </td>
  </tr>
</table>

## License

LGPL, whole repo. Use it in commercial machines, keep your machine code closed if you want, share changes to the library. Details in [LICENSE](LICENSE).

---

<p align="center">
  <a href="https://www.qitech.de">qitech.de</a> ·
  <a href="https://www.youtube.com/@qitechde">QiTech YouTube</a> ·
  <!-- TODO: add the link of the QiTech Software YouTube channel -->
  <a href="#">QiTech Software YouTube</a>
</p>

<p align="center"><sub>Made with ❤️ by QiTech in Darmstadt, Germany</sub></p>
