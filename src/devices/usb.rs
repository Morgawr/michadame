use anyhow::{anyhow, Context, Result};

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct UsbBusAddress {
    bus: u8,
    addr: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UsbVidPid {
    vid: u16,
    pid: u16,
}

impl UsbVidPid {
    fn from_descriptor(desc: &rusb::DeviceDescriptor) -> Self {
        Self {
            vid: desc.vendor_id(),
            pid: desc.product_id(),
        }
    }

    fn parse(device_id: &str) -> Result<Self> {
        let mut parts = device_id.split(':');
        let (Some(vid_str), Some(pid_str), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(anyhow!("Invalid device ID format. Expected VID:PID"));
        };
        Ok(Self {
            vid: u16::from_str_radix(vid_str, 16)?,
            pid: u16::from_str_radix(pid_str, 16)?,
        })
    }

    fn format_id(self) -> String {
        format!("{:04x}:{:04x}", self.vid, self.pid)
    }
}

struct SysfsUsbEntry {
    id: String,
    label: String,
    bus_addr: Option<UsbBusAddress>,
}

#[derive(Default, Debug)]
struct SysfsUsbNames {
    by_bus_addr: HashMap<UsbBusAddress, String>,
    by_id: HashMap<String, String>,
}

impl SysfsUsbNames {
    fn lookup(&self, location: UsbBusAddress, id: &str) -> Option<String> {
        self.by_bus_addr
            .get(&location)
            .or_else(|| self.by_id.get(id))
            .cloned()
    }
}

fn read_trimmed_sysfs_attr(dir: &Path, attr: &str) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join(attr)).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn format_sysfs_usb_label(manufacturer: Option<&str>, product: Option<&str>) -> Option<String> {
    let prod = product?.trim();
    if prod.is_empty() {
        return None;
    }
    if let Some(mfg) = manufacturer.map(str::trim).filter(|m| !m.is_empty()) {
        if !mfg.starts_with("Linux ")
            && !prod
                .to_ascii_lowercase()
                .starts_with(&mfg.to_ascii_lowercase())
        {
            return Some(format!("{mfg} {prod}"));
        }
    }
    Some(prod.to_string())
}

fn read_sysfs_bus_addr(dir: &Path) -> Option<UsbBusAddress> {
    let bus = read_trimmed_sysfs_attr(dir, "busnum")?.parse::<u8>().ok()?;
    let addr = read_trimmed_sysfs_attr(dir, "devnum")?.parse::<u8>().ok()?;
    Some(UsbBusAddress { bus, addr })
}

fn read_sysfs_usb_entry(dir: &Path) -> Option<SysfsUsbEntry> {
    let vid = u16::from_str_radix(&read_trimmed_sysfs_attr(dir, "idVendor")?, 16).ok()?;
    let pid = u16::from_str_radix(&read_trimmed_sysfs_attr(dir, "idProduct")?, 16).ok()?;
    let mfg = read_trimmed_sysfs_attr(dir, "manufacturer");
    let prod = read_trimmed_sysfs_attr(dir, "product");
    let label = format_sysfs_usb_label(mfg.as_deref(), prod.as_deref())?;
    let id = UsbVidPid { vid, pid }.format_id();
    let bus_addr = read_sysfs_bus_addr(dir);
    Some(SysfsUsbEntry {
        id,
        label,
        bus_addr,
    })
}

/// Reads cached USB device strings directly from Linux sysfs (`/sys/bus/usb/devices/*`)
/// without spawning `lsusb` or opening USB device handles for live EP0 descriptor transfers.
fn read_sysfs_usb_names_from(sysfs_root: &Path) -> SysfsUsbNames {
    let mut out = SysfsUsbNames::default();
    let Ok(entries) = std::fs::read_dir(sysfs_root) else {
        return out;
    };

    let parsed = entries
        .flatten()
        // Skip USB interface subdirectories (e.g. `1-2:1.0`).
        .filter(|entry| !entry.file_name().to_string_lossy().contains(':'))
        .filter_map(|entry| read_sysfs_usb_entry(&entry.path()));

    for item in parsed {
        out.by_id
            .entry(item.id)
            .or_insert_with(|| item.label.clone());
        if let Some(bus_addr) = item.bus_addr {
            out.by_bus_addr.insert(bus_addr, item.label);
        }
    }

    out
}

fn parse_lsusb_line(line: &str) -> Option<(String, String)> {
    let rest = &line[line.find("ID ")? + 3..];
    if rest.len() >= 9 && rest.as_bytes()[4] == b':' {
        Some((rest[0..9].to_string(), rest[9..].trim().to_string()))
    } else {
        None
    }
}

fn parse_lsusb_output(out_str: &str) -> HashMap<String, String> {
    out_str.lines().filter_map(parse_lsusb_line).collect()
}

fn get_lsusb_names() -> HashMap<String, String> {
    Command::new("lsusb")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|out_str| parse_lsusb_output(&out_str))
        .unwrap_or_default()
}

fn read_device_product_name(
    device: &rusb::Device<rusb::GlobalContext>,
    desc: &rusb::DeviceDescriptor,
) -> std::result::Result<Option<String>, rusb::Error> {
    let handle = device.open()?;
    let product = handle
        .read_product_string_ascii(desc)
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    Ok(product)
}

fn lookup_lsusb_or_default(
    fallback_lsusb: &mut Option<HashMap<String, String>>,
    id: &str,
    restricted: bool,
) -> String {
    fallback_lsusb
        .get_or_insert_with(get_lsusb_names)
        .get(id)
        .cloned()
        .unwrap_or_else(|| {
            if restricted {
                "Restricted System Device".to_string()
            } else {
                "Generic Device".to_string()
            }
        })
}

fn resolve_usb_device_name(
    device: &rusb::Device<rusb::GlobalContext>,
    desc: &rusb::DeviceDescriptor,
    sysfs_names: &SysfsUsbNames,
    fallback_lsusb: &mut Option<HashMap<String, String>>,
) -> String {
    let id = UsbVidPid::from_descriptor(desc).format_id();
    let location = UsbBusAddress {
        bus: device.bus_number(),
        addr: device.address(),
    };
    // 1. Prefer kernel-cached sysfs descriptor strings (zero USB EP0 traffic, zero subprocesses).
    if let Some(sysfs_name) = sysfs_names.lookup(location, &id) {
        return sysfs_name;
    }
    // 2. Fallback to libusb string descriptor read, then lazy `lsusb` lookup.
    match read_device_product_name(device, desc) {
        Ok(Some(name)) => name,
        Ok(None) => lookup_lsusb_or_default(fallback_lsusb, &id, false),
        Err(_) => lookup_lsusb_or_default(fallback_lsusb, &id, true),
    }
}

pub fn find_usb_devices() -> Result<Vec<(String, String)>> {
    let mut result = Vec::new();
    let sysfs_names = read_sysfs_usb_names_from(Path::new("/sys/bus/usb/devices"));
    let devices = rusb::devices()?;
    let mut fallback_lsusb: Option<HashMap<String, String>> = None;

    for device in devices.iter() {
        let Ok(desc) = device.device_descriptor() else {
            continue;
        };
        let id = UsbVidPid::from_descriptor(&desc).format_id();
        // Deduplicate IDs early in case of multi-device / hub entries.
        if result.iter().any(|(existing_id, _)| existing_id == &id) {
            continue;
        }
        let name = resolve_usb_device_name(&device, &desc, &sysfs_names, &mut fallback_lsusb);
        result.push((id, name));
    }
    result.sort();
    Ok(result)
}

fn find_matching_usb_device(
    devices: &rusb::DeviceList<rusb::GlobalContext>,
    target: UsbVidPid,
) -> Option<rusb::Device<rusb::GlobalContext>> {
    devices.iter().find(|device| {
        device
            .device_descriptor()
            .is_ok_and(|desc| UsbVidPid::from_descriptor(&desc) == target)
    })
}

fn try_native_usb_reset(device: &rusb::Device<rusb::GlobalContext>, target: UsbVidPid) -> bool {
    let handle = match device.open() {
        Ok(handle) => handle,
        Err(e) => {
            tracing::warn!(
                "Insufficient privileges to open bus natively: {}. Falling back to pkexec.",
                e
            );
            return false;
        }
    };
    if let Err(e) = handle.reset() {
        tracing::warn!("Native reset failed: {}. Falling back to pkexec.", e);
        return false;
    }
    tracing::info!(
        "Successfully sent IOCTL port reset to USB bus {:04x}:{:04x}",
        target.vid,
        target.pid
    );
    true
}

fn run_pkexec_usbreset(device_id: &str) -> Result<()> {
    let status = Command::new("pkexec")
        .arg("usbreset")
        .arg(device_id)
        .status()
        .context("Failed to execute 'pkexec usbreset'. Is pkexec and usbreset installed?")?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("'pkexec usbreset' failed with status: {}", status))
    }
}

pub fn reset_usb_device(device_id: &str) -> Result<()> {
    let target = UsbVidPid::parse(device_id)?;
    let devices = rusb::devices()?;
    let Some(device) = find_matching_usb_device(&devices, target) else {
        return Err(anyhow!("Device not currently connected to the bus."));
    };
    if try_native_usb_reset(&device, target) {
        return Ok(());
    }
    run_pkexec_usbreset(device_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_lsusb_output() {
        let sample_output = "\
Bus 001 Device 001: ID 1d6b:0002 Linux Foundation 2.0 root hub
Bus 001 Device 005: ID 054c:0ce6 Sony Corp. DualSense wireless controller (PS5)
Bus 001 Device 038: ID 1397:00d4 BEHRINGER International GmbH X18/XR18
Bus 004 Device 002: ID 345f:2131 MACROSILICON UGREEN 25773\n";

        let names = parse_lsusb_output(sample_output);

        assert_eq!(
            names.get("1d6b:0002").unwrap(),
            "Linux Foundation 2.0 root hub"
        );
        assert_eq!(
            names.get("054c:0ce6").unwrap(),
            "Sony Corp. DualSense wireless controller (PS5)"
        );
        assert_eq!(
            names.get("1397:00d4").unwrap(),
            "BEHRINGER International GmbH X18/XR18"
        );
        assert_eq!(names.get("345f:2131").unwrap(), "MACROSILICON UGREEN 25773");
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn test_parse_lsusb_output_invalid_lines() {
        let sample_output = "\
Some random text
Bus 001 Device 001 ID missing colon
Bus 001 Device 005: ID 1234:567
Bus 001 Device 038: ID 1397:00d4 Valid Device\n";

        let names = parse_lsusb_output(sample_output);

        // Should ignore invalid lines and successfully parse the valid one
        assert_eq!(names.get("1397:00d4").unwrap(), "Valid Device");
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn test_read_sysfs_usb_names_from_synthetic_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // 1. Capture card with distinct manufacturer + product
        let dev1 = root.join("4-2");
        std::fs::create_dir_all(&dev1).unwrap();
        std::fs::write(dev1.join("idVendor"), "345f\n").unwrap();
        std::fs::write(dev1.join("idProduct"), "2131\n").unwrap();
        std::fs::write(dev1.join("busnum"), "4\n").unwrap();
        std::fs::write(dev1.join("devnum"), "2\n").unwrap();
        std::fs::write(dev1.join("manufacturer"), "MACROSILICON\n").unwrap();
        std::fs::write(dev1.join("product"), "UGREEN 25773\n").unwrap();

        // 2. Device whose product already starts with manufacturer (no duplicate prefix)
        let dev2 = root.join("1-5");
        std::fs::create_dir_all(&dev2).unwrap();
        std::fs::write(dev2.join("idVendor"), "054C\n").unwrap();
        std::fs::write(dev2.join("idProduct"), "0CE6\n").unwrap();
        std::fs::write(dev2.join("busnum"), "1\n").unwrap();
        std::fs::write(dev2.join("devnum"), "5\n").unwrap();
        std::fs::write(dev2.join("manufacturer"), "Sony\n").unwrap();
        std::fs::write(dev2.join("product"), "Sony DualSense\n").unwrap();

        // 3. Root hub with Linux kernel hcd manufacturer string -> keeps clean product name
        let hub = root.join("usb1");
        std::fs::create_dir_all(&hub).unwrap();
        std::fs::write(hub.join("idVendor"), "1d6b\n").unwrap();
        std::fs::write(hub.join("idProduct"), "0002\n").unwrap();
        std::fs::write(hub.join("busnum"), "1\n").unwrap();
        std::fs::write(hub.join("devnum"), "1\n").unwrap();
        std::fs::write(hub.join("manufacturer"), "Linux 6.12.0 xhci-hcd\n").unwrap();
        std::fs::write(hub.join("product"), "xHCI Host Controller\n").unwrap();

        // 4. Interface directory (`4-2:1.0`) should be ignored
        let iface = root.join("4-2:1.0");
        std::fs::create_dir_all(&iface).unwrap();
        std::fs::write(iface.join("idVendor"), "345f\n").unwrap();
        std::fs::write(iface.join("idProduct"), "2131\n").unwrap();
        std::fs::write(iface.join("product"), "Wrong Interface Name\n").unwrap();

        let sysfs = read_sysfs_usb_names_from(root);
        assert_eq!(
            sysfs
                .lookup(UsbBusAddress { bus: 4, addr: 2 }, "345f:2131")
                .as_deref(),
            Some("MACROSILICON UGREEN 25773")
        );
        assert_eq!(
            sysfs
                .lookup(UsbBusAddress { bus: 1, addr: 5 }, "054c:0ce6")
                .as_deref(),
            Some("Sony DualSense")
        );
        assert_eq!(
            sysfs
                .lookup(UsbBusAddress { bus: 1, addr: 1 }, "1d6b:0002")
                .as_deref(),
            Some("xHCI Host Controller")
        );
        assert_eq!(
            sysfs.lookup(UsbBusAddress { bus: 9, addr: 9 }, "dead:beef"),
            None
        );
    }
}
