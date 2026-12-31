use crate::commands::interactive::{RawModeGuard, poll_key};
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
use crossterm::{cursor, queue, terminal};
use rcp2_protocol::transport::hid::{KNOWN_PIDS, PortType, VENDOR_ID, known_pid};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

const USB_DEVICES_DIR: &str = "/sys/bus/usb/devices";
const USBHID_QUIRKS_PARAM: &str = "/sys/module/usbhid/parameters/quirks";

const HID_QUIRK_ALWAYS_POLL: u32 = 0x0000_0400;

const MAX_USBHID_QUIRKS: usize = 4;

struct UsbDevice {
    product_id: u16,
    product: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Quirk {
    vendor: u16,
    product: u16,
    mask: u32,
}

#[derive(Debug, PartialEq)]
struct Entry {
    vendor: u16,
    product: u16,
    model: &'static str,
    label: String,
    connected: bool,
    existing: Option<u32>,
    selected: bool,
}

impl Entry {
    fn is_rode(&self) -> bool {
        self.vendor == VENDOR_ID
    }

    fn mask(&self) -> u32 {
        let existing = self.existing.unwrap_or(0);
        if self.is_rode() {
            existing | HID_QUIRK_ALWAYS_POLL
        } else {
            existing
        }
    }

    fn note(&self) -> String {
        let mut notes = Vec::new();
        if self.connected {
            notes.push("connected".to_owned());
        }
        match self.existing {
            Some(mask) if self.is_rode() && mask & HID_QUIRK_ALWAYS_POLL != 0 => {
                notes.push("active".to_owned());
            }
            Some(mask) => notes.push(format!("set, mask 0x{mask:08x}")),
            None => {}
        }
        notes.join(", ")
    }
}

pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
    // sysfs instead of hidapi: also sees devices without hidraw node (e.g. blocked by USBGuard)
    let devices = rode_usb_devices(Path::new(USB_DEVICES_DIR));
    let param = std::fs::read_to_string(USBHID_QUIRKS_PARAM).unwrap_or_default();
    let (existing, invalid) = parse_quirks(&param);
    let mut entries = build_entries(&devices, &existing);
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();

    for raw in &invalid {
        eprintln!("warning: ignoring invalid usbhid.quirks entry `{raw}`");
    }

    if interactive {
        if !entries.iter().any(|e| e.connected) {
            eprintln!(
                "no R\u{00D8}DECaster connected via the main USB-C port - pick the modes yourself"
            );
        }
        select(&mut entries)?;
    } else {
        if !entries.iter().any(|e| e.connected) {
            let port = |p| devices.iter().any(|d| port_of(d.product_id) == Some(p));
            return Err(if port(PortType::Updating) {
                "R\u{00D8}DECaster is updating its firmware - wait until the update has finished"
            } else if port(PortType::Secondary) {
                "R\u{00D8}DECaster found on the secondary USB port - connect it via the main \
                 USB-C port and run this again"
            } else {
                "no R\u{00D8}DECaster found - connect it via the main USB-C port and run this again"
            }
            .into());
        }
        check_selection(&entries)?;
    }

    let Some(line) = quirk_line(&entries) else {
        return Err("nothing selected".into());
    };
    println!("{line}");

    if interactive {
        print_hints(&entries, &existing);
    }
    Ok(())
}

fn print_hints(entries: &[Entry], existing: &[Quirk]) {
    let selected: Vec<Quirk> = entries
        .iter()
        .filter(|e| e.selected)
        .map(|e| Quirk {
            vendor: e.vendor,
            product: e.product,
            mask: e.mask(),
        })
        .collect();
    let unchanged =
        selected.len() == existing.len() && selected.iter().all(|q| existing.contains(q));

    eprintln!();
    if unchanged {
        eprintln!("This is already active in the running kernel. Nothing to do.");
        return;
    }
    eprintln!("Add this to your kernel command line, replacing any existing usbhid.quirks=,");
    eprintln!("and reboot.");
}

fn select(entries: &mut [Entry]) -> Result<(), Box<dyn std::error::Error>> {
    let mut err = std::io::stderr();
    let mut cursor_at = entries.iter().position(|e| e.selected).unwrap_or(0);
    let mut offset = 0;
    let mut message = String::new();

    let _raw = RawModeGuard::enter()?;
    let _screen = Screen::enter(&mut err)?;
    let mut size = terminal::size()?;
    draw(&mut err, entries, cursor_at, &mut offset, &message, size)?;

    loop {
        let Some(key) = poll_key(Duration::from_millis(250))? else {
            let now = terminal::size()?;
            if now != size {
                size = now;
                draw(&mut err, entries, cursor_at, &mut offset, &message, size)?;
            }
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        message.clear();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => cursor_at = cursor_at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                cursor_at = (cursor_at + 1).min(entries.len().saturating_sub(1));
            }
            KeyCode::Char(' ') => {
                if let Err(e) = toggle(entries, cursor_at) {
                    message = e;
                }
            }
            KeyCode::Enter => match check_selection(entries) {
                Ok(()) => return Ok(()),
                Err(e) => message = e,
            },
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Err("aborted".into());
            }
            KeyCode::Char('q') | KeyCode::Esc => return Err("aborted".into()),
            _ => {}
        }
        draw(&mut err, entries, cursor_at, &mut offset, &message, size)?;
    }
}

fn draw(
    out: &mut impl Write,
    entries: &[Entry],
    cursor_at: usize,
    offset: &mut usize,
    message: &str,
    (width, height): (u16, u16),
) -> std::io::Result<()> {
    let width = usize::from(width);
    let visible = usize::from(height).saturating_sub(4).max(1);
    if cursor_at < *offset {
        *offset = cursor_at;
    } else if cursor_at >= *offset + visible {
        *offset = cursor_at + 1 - visible;
    }

    queue!(
        out,
        cursor::MoveTo(0, 0),
        terminal::Clear(terminal::ClearType::All)
    )?;
    let mut lines = vec![
        format!(
            "Select usbhid.quirks entries (max {MAX_USBHID_QUIRKS})  space: toggle, enter: confirm, q: abort"
        ),
        String::new(),
    ];
    for (i, e) in entries.iter().enumerate().skip(*offset).take(visible) {
        lines.push(format!(
            "{} [{}] {:04x}:{:04x} {:<6} {:<39} {}",
            if i == cursor_at { '>' } else { ' ' },
            if e.selected { 'x' } else { ' ' },
            e.vendor,
            e.product,
            e.model,
            e.label,
            e.note()
        ));
    }
    lines.push(String::new());
    let count = entries.iter().filter(|e| e.selected).count();
    lines.push(format!("{count}/{MAX_USBHID_QUIRKS} selected  {message}"));

    let text: Vec<String> = lines
        .iter()
        .map(|l| l.chars().take(width).collect())
        .collect();
    write!(out, "{}", text.join("\r\n"))?;
    out.flush()
}

struct Screen;

impl Screen {
    fn enter(out: &mut impl Write) -> std::io::Result<Self> {
        queue!(out, terminal::EnterAlternateScreen, cursor::Hide)?;
        Ok(Screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let mut err = std::io::stderr();
        let _ = queue!(err, cursor::Show, terminal::LeaveAlternateScreen);
        let _ = err.flush();
    }
}

fn check_selection(entries: &[Entry]) -> Result<(), String> {
    match entries.iter().filter(|e| e.selected).count() {
        0 => Err("select at least one entry".to_owned()),
        n if n > MAX_USBHID_QUIRKS => Err(format!(
            "{n} entries selected, the kernel accepts at most {MAX_USBHID_QUIRKS}"
        )),
        _ => Ok(()),
    }
}

fn toggle(entries: &mut [Entry], i: usize) -> Result<(), String> {
    let count = entries.iter().filter(|e| e.selected).count();
    let Some(entry) = entries.get_mut(i) else {
        return Ok(());
    };
    if !entry.selected && count >= MAX_USBHID_QUIRKS {
        return Err(format!(
            "the kernel accepts at most {MAX_USBHID_QUIRKS} entries - deselect one first"
        ));
    }
    entry.selected = !entry.selected;
    Ok(())
}

fn rode_usb_devices(dir: &Path) -> Vec<UsbDevice> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let read = |p: &Path, name: &str| {
        std::fs::read_to_string(p.join(name))
            .map(|s| s.trim().to_owned())
            .ok()
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            let vendor = u16::from_str_radix(&read(&path, "idVendor")?, 16).ok()?;
            let product_id = u16::from_str_radix(&read(&path, "idProduct")?, 16).ok()?;
            (vendor == VENDOR_ID).then(|| UsbDevice {
                product_id,
                product: read(&path, "product").unwrap_or_default(),
            })
        })
        .collect()
}

fn port_of(pid: u16) -> Option<PortType> {
    known_pid(pid).map(|k| k.port)
}

// Like the kernel: `0x` prefixes required, a later entry for the same device wins.
fn parse_quirks(param: &str) -> (Vec<Quirk>, Vec<String>) {
    let hex = |s: &str| u32::from_str_radix(s.trim().strip_prefix("0x")?, 16).ok();
    let mut quirks: Vec<Quirk> = Vec::new();
    let mut invalid = Vec::new();
    for raw in param.trim().split(',').map(str::trim) {
        if raw.is_empty() || raw == "(null)" {
            continue;
        }
        let mut parts = raw.split(':');
        let parsed = (
            parts
                .next()
                .and_then(hex)
                .and_then(|v| u16::try_from(v).ok()),
            parts
                .next()
                .and_then(hex)
                .and_then(|v| u16::try_from(v).ok()),
            parts.next().and_then(hex),
        );
        let (Some(vendor), Some(product), Some(mask)) = parsed else {
            invalid.push(raw.to_owned());
            continue;
        };
        quirks.retain(|q| (q.vendor, q.product) != (vendor, product));
        quirks.push(Quirk {
            vendor,
            product,
            mask,
        });
    }
    (quirks, invalid)
}

fn build_entries(devices: &[UsbDevice], existing: &[Quirk]) -> Vec<Entry> {
    let is_connected = |pid: u16| devices.iter().any(|d| d.product_id == pid);
    let existing_mask = |vendor: u16, pid: u16| {
        existing
            .iter()
            .find(|q| (q.vendor, q.product) == (vendor, pid))
            .map(|q| q.mask)
    };
    let entry = |vendor: u16, product: u16, model: &'static str, label: String, connected| {
        let existing = existing_mask(vendor, product);
        Entry {
            vendor,
            product,
            model,
            label,
            connected,
            existing,
            selected: connected || existing.is_some(),
        }
    };

    let mut entries: Vec<Entry> = KNOWN_PIDS
        .iter()
        .filter(|k| k.port == PortType::Main)
        .map(|k| {
            let model = k.model.profile().short_name;
            entry(
                VENDOR_ID,
                k.pid,
                model,
                k.label.to_owned(),
                is_connected(k.pid),
            )
        })
        .collect();

    for d in devices {
        let known = entries
            .iter()
            .any(|e| e.is_rode() && e.product == d.product_id);
        let rodecaster = d.product.to_ascii_lowercase().contains("rodecaster");
        if !known && rodecaster && port_of(d.product_id).is_none() {
            entries.push(entry(
                VENDOR_ID,
                d.product_id,
                "unknown",
                format!("{} (unknown PID, please report)", d.product),
                true,
            ));
        }
    }

    for q in existing {
        if !entries
            .iter()
            .any(|e| (e.vendor, e.product) == (q.vendor, q.product))
        {
            let model = if q.vendor == VENDOR_ID {
                "RØDE"
            } else {
                "other"
            };
            entries.push(entry(
                q.vendor,
                q.product,
                model,
                "existing entry".to_owned(),
                false,
            ));
        }
    }
    entries
}

fn quirk_line(entries: &[Entry]) -> Option<String> {
    let parts: Vec<String> = entries
        .iter()
        .filter(|e| e.selected)
        .map(|e| format!("0x{:04x}:0x{:04x}:0x{:08x}", e.vendor, e.product, e.mask()))
        .collect();
    (!parts.is_empty()).then(|| format!("usbhid.quirks={}", parts.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(product_id: u16, product: &str) -> UsbDevice {
        UsbDevice {
            product_id,
            product: product.to_owned(),
        }
    }

    fn selected(entries: &[Entry]) -> Vec<(u16, u16)> {
        entries
            .iter()
            .filter(|e| e.selected)
            .map(|e| (e.vendor, e.product))
            .collect()
    }

    #[test]
    fn connected_device_starts_selected() {
        let entries = build_entries(&[dev(0x0092, "RODECaster Pro II"), dev(0x0026, "")], &[]);
        assert_eq!(selected(&entries), vec![(0x19f7, 0x0092)]);
        assert_eq!(
            quirk_line(&entries).as_deref(),
            Some("usbhid.quirks=0x19f7:0x0092:0x00000400")
        );
    }

    #[test]
    fn unknown_rodecaster_is_offered_but_not_other_rode_devices() {
        let entries = build_entries(
            &[
                dev(0x0123, "RODECaster Something"),
                dev(0x0456, "NT-USB Mini"),
                dev(0x004e, "RODECaster Duo"),
            ],
            &[],
        );
        assert_eq!(selected(&entries), vec![(0x19f7, 0x0123)]);
        let main = KNOWN_PIDS
            .iter()
            .filter(|k| k.port == PortType::Main)
            .count();
        assert_eq!(entries.len(), main + 1);
    }

    #[test]
    fn existing_entries_are_merged() {
        let existing = [
            Quirk {
                vendor: 0x19f7,
                product: 0x0037,
                mask: 0x400,
            },
            Quirk {
                vendor: 0x19f7,
                product: 0x0078,
                mask: 0x4,
            },
            Quirk {
                vendor: 0x046d,
                product: 0xc52b,
                mask: 0x4,
            },
        ];
        let entries = build_entries(&[dev(0x0037, "RODECaster Pro II")], &existing);
        assert_eq!(
            quirk_line(&entries).as_deref(),
            Some(
                "usbhid.quirks=0x19f7:0x0037:0x00000400,0x19f7:0x0078:0x00000404,\
                 0x046d:0xc52b:0x00000004"
            )
        );
    }

    #[test]
    fn toggle_enforces_the_kernel_limit() {
        let mut entries = build_entries(&[], &[]);
        for i in 0..MAX_USBHID_QUIRKS {
            toggle(&mut entries, i).unwrap();
        }
        assert!(toggle(&mut entries, MAX_USBHID_QUIRKS).is_err());
        toggle(&mut entries, 0).unwrap();
        toggle(&mut entries, MAX_USBHID_QUIRKS).unwrap();
        assert_eq!(selected(&entries).len(), MAX_USBHID_QUIRKS);
    }

    #[test]
    fn existing_entry_for_secondary_port_is_not_connected() {
        let existing = [Quirk {
            vendor: 0x19f7,
            product: 0x0026,
            mask: 0x4,
        }];
        let entries = build_entries(&[dev(0x0026, "RODECaster Pro II")], &existing);
        assert!(entries.iter().all(|e| !e.connected));
    }

    #[test]
    fn updating_device_is_neither_offered_nor_connected() {
        let entries = build_entries(&[dev(0x0030, "RODECaster Pro II")], &[]);
        assert!(entries.iter().all(|e| e.product != 0x0030 && !e.connected));
    }

    #[test]
    fn preselection_over_the_limit_is_rejected() {
        let existing: Vec<Quirk> = (1..=4)
            .map(|product| Quirk {
                vendor: 0x1234,
                product,
                mask: 0x4,
            })
            .collect();
        let entries = build_entries(&[dev(0x0037, "RODECaster Pro II")], &existing);
        assert_eq!(selected(&entries).len(), 5);
        assert!(check_selection(&entries).is_err());
    }

    #[test]
    fn nothing_selected_gives_no_line() {
        assert_eq!(quirk_line(&build_entries(&[], &[])), None);
    }

    #[test]
    fn parses_kernel_param() {
        let (quirks, invalid) =
            parse_quirks("0x19f7:0x0037:0x00000400,0x046d:0xc52b:0x4,(null),(null)\n");
        assert_eq!(
            quirks,
            vec![
                Quirk {
                    vendor: 0x19f7,
                    product: 0x0037,
                    mask: 0x400
                },
                Quirk {
                    vendor: 0x046d,
                    product: 0xc52b,
                    mask: 0x4
                },
            ]
        );
        assert_eq!(invalid, Vec::<String>::new());
    }

    #[test]
    fn rejects_entries_without_hex_prefix() {
        let (quirks, invalid) = parse_quirks("19f7:0050:400,(null)");
        assert_eq!(quirks, Vec::new());
        assert_eq!(invalid, vec!["19f7:0050:400".to_owned()]);
    }

    #[test]
    fn later_entry_replaces_earlier_one() {
        let (quirks, _) = parse_quirks("0x19f7:0x0050:0x400,0x19f7:0x0050:0x4");
        assert_eq!(
            quirks,
            vec![Quirk {
                vendor: 0x19f7,
                product: 0x0050,
                mask: 0x4
            }]
        );
    }
}
