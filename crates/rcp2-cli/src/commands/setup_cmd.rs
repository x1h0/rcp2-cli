mod quirk;

use rcp2_protocol::transport::hid::{KNOWN_PIDS, PortType, VENDOR_ID};
use std::fmt::Write as _;
use std::io::IsTerminal;

const UDEV_RULES_DIR: &str = "/etc/udev/rules.d/";

#[derive(clap::Subcommand)]
pub enum SetupAction {
    /// Print udev rules that grant non-root access to the device
    Udev,
    /// Pick devices and print the usbhid kernel parameter that prevents the
    /// device freeze on exit
    Quirk,
}

/// # Errors
/// Returns an error if `quirk` finds no device or the selection is aborted.
pub fn setup(action: &SetupAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        SetupAction::Udev => {
            udev();
            Ok(())
        }
        SetupAction::Quirk => quirk::run(),
    }
}

fn udev() {
    print!("{}", udev_rules());
    if std::io::stdout().is_terminal() {
        eprintln!();
        eprintln!("To install the rules:");
        eprintln!("  rcp2-cli setup udev > 50-rodecaster.rules");
        eprintln!("  sudo install -m 644 50-rodecaster.rules {UDEV_RULES_DIR}");
        eprintln!("  sudo udevadm control --reload-rules && sudo udevadm trigger");
    }
}

fn udev_rules() -> String {
    let mut out = String::new();
    let mut model = None;
    for k in KNOWN_PIDS.iter().filter(|k| k.port == PortType::Main) {
        if model != Some(k.model) {
            if model.is_some() {
                out.push('\n');
            }
            let _ = writeln!(out, "# {}", k.model);
            model = Some(k.model);
        }
        let _ = writeln!(
            out,
            "# {}\nKERNEL==\"hidraw*\", ATTRS{{idVendor}}==\"{VENDOR_ID:04x}\", \
             ATTRS{{idProduct}}==\"{:04x}\", TAG+=\"uaccess\"",
            k.label, k.pid
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udev_rule_format() {
        let rules = udev_rules();
        assert!(rules.starts_with(
            "# R\u{00D8}DECaster Pro II\n# USB 1 out: off, in: standard\n\
             KERNEL==\"hidraw*\", ATTRS{idVendor}==\"19f7\", ATTRS{idProduct}==\"0037\", \
             TAG+=\"uaccess\"\n"
        ));
        assert!(!rules.contains("\"0026\""));
    }
}
