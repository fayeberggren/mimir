use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

pub async fn execute(cancel: CancellationToken) -> Result<Value> {
    ensure!(
        !cancel.is_cancelled(),
        "Local ecosystem inspection cancelled"
    );
    tokio::task::spawn_blocking(collect)
        .await
        .map_err(Into::into)
}

fn lines(path: impl AsRef<Path>, max_lines: usize) -> Vec<String> {
    fs::File::open(path)
        .ok()
        .map(|file| {
            BufReader::new(file.take(1024 * 1024))
                .lines()
                .take(max_lines)
                .map_while(Result::ok)
                .collect()
        })
        .unwrap_or_default()
}

fn first_line(path: impl AsRef<Path>) -> String {
    lines(path, 1)
        .first()
        .map(|line| line.trim().to_owned())
        .unwrap_or_default()
}

fn read_directory(path: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

fn key_values(path: impl AsRef<Path>, delimiter: char) -> Value {
    let mut values = serde_json::Map::new();
    for line in lines(path, 2000) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(delimiter) else {
            continue;
        };
        let key = key.trim();
        if !key.is_empty() {
            let value = value.trim();
            values.insert(
                key.into(),
                json!(
                    value
                        .strip_prefix('"')
                        .and_then(|value| value.strip_suffix('"'))
                        .unwrap_or(value)
                ),
            );
        }
    }
    Value::Object(values)
}

fn collect() -> Value {
    let os = collect_os();
    json!({"kernel_version":os["kernel"]["release"].as_str().unwrap_or(""),"os":os,"os_age":collect_age(),
        "hardware":{"cpu":collect_cpu(),"gpu":collect_gpu(),"memory":collect_memory(),"storage":collect_storage(),"system":collect_system()},
        "software":collect_software(),"other":collect_other()})
}

fn collect_os() -> Value {
    let mut os = json!({"type":env::consts::OS});
    let release = key_values("/etc/os-release", '=');
    if release
        .as_object()
        .is_some_and(|release| !release.is_empty())
    {
        os["distribution"] = json!({"name":release["NAME"].as_str().unwrap_or(""),"id":release["ID"].as_str().unwrap_or(""),
            "version":release["VERSION"].as_str().unwrap_or(""),"version_id":release["VERSION_ID"].as_str().unwrap_or(""),
            "pretty_name":release["PRETTY_NAME"].as_str().unwrap_or("")});
    }
    #[cfg(target_os = "linux")]
    {
        os["kernel"] = json!({"sysname":first_line("/proc/sys/kernel/ostype"),"release":first_line("/proc/sys/kernel/osrelease"),
            "version":first_line("/proc/sys/kernel/version"),"machine":env::consts::ARCH,"node_name":first_line("/proc/sys/kernel/hostname")});
    }
    os
}

fn collect_age() -> Value {
    let mut candidates = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for (path, source) in [
            ("/var/log/installer", "installer_log_directory_ctime"),
            ("/etc/machine-id", "machine_id_ctime"),
            ("/", "root_filesystem_ctime"),
        ] {
            if let Ok(info) = fs::metadata(path) {
                let timestamp = info.ctime();
                let now = chrono::Utc::now().timestamp();
                let mut candidate = json!({"source":source,"path":path,"unix_seconds":timestamp});
                if now > timestamp {
                    candidate["approx_age_days"] = json!((now - timestamp) / 86400);
                }
                candidates.push(candidate);
            }
        }
    }
    json!({"note":"Best-effort local estimate; Linux does not expose a universal install date.","candidates":candidates})
}

fn collect_cpu() -> Value {
    let mut cpu = json!({});
    let mut processors = 0;
    for line in lines("/proc/cpuinfo", 20000) {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "model name" | "Hardware" | "Processor" if cpu.get("model").is_none() => {
                cpu["model"] = json!(value)
            }
            "vendor_id" | "CPU implementer" if cpu.get("vendor").is_none() => {
                cpu["vendor"] = json!(value)
            }
            "processor" => processors += 1,
            _ => {}
        }
    }
    if processors > 0 {
        cpu["reported_processors"] = json!(processors);
    }
    let online = first_line("/sys/devices/system/cpu/online");
    let logical_cores = online
        .split(',')
        .filter_map(|range| {
            if let Some((start, end)) = range.split_once('-') {
                let (start, end) = (start.parse::<u64>().ok()?, end.parse::<u64>().ok()?);
                end.checked_sub(start)?.checked_add(1)
            } else {
                range.parse::<u64>().ok().map(|_| 1)
            }
        })
        .sum::<u64>();
    if logical_cores > 0 {
        cpu["logical_cores"] = json!(logical_cores);
    } else if let Ok(cores) = std::thread::available_parallelism() {
        cpu["logical_cores"] = json!(cores.get());
    }
    cpu
}

fn collect_memory() -> Value {
    let info = key_values("/proc/meminfo", ':');
    let mut memory = json!({});
    for (source, target) in [
        ("MemTotal", "total_bytes"),
        ("MemFree", "free_bytes"),
        ("SwapFree", "available_swap_bytes"),
        ("SwapTotal", "total_swap_bytes"),
    ] {
        if let Some(bytes) = info[source]
            .as_str()
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
            .and_then(|value| value.checked_mul(1024))
        {
            memory[target] = json!(bytes);
        }
    }
    let mut modules = Vec::new();
    for path in read_directory("/sys/firmware/dmi/entries") {
        if modules.len() >= 64 {
            break;
        }
        if !path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("17-"))
        {
            continue;
        }
        let mut raw = Vec::new();
        if let Ok(file) = fs::File::open(path.join("raw"))
            && file.take(65536).read_to_end(&mut raw).is_ok()
            && let Some(mut module) = memory_module(&raw)
        {
            module["entry"] = json!(path.file_name().unwrap().to_string_lossy());
            modules.push(module);
        }
    }
    if modules.is_empty() {
        for controller in read_directory("/sys/devices/system/edac/mc") {
            if !controller
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("mc"))
            {
                continue;
            }
            for dimm in read_directory(&controller) {
                if modules.len() >= 64 {
                    break;
                }
                if !dimm
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("dimm"))
                {
                    continue;
                }
                let mut module = json!({"source":"edac_sysfs","controller":controller.file_name().unwrap().to_string_lossy(),
                    "entry":dimm.file_name().unwrap().to_string_lossy(),"cas_latency":null,"cas_latency_note":"Not exposed by EDAC sysfs on this system."});
                for (file, key) in [
                    ("dimm_label", "label"),
                    ("dimm_location", "location"),
                    ("dimm_mem_type", "type"),
                ] {
                    let value = first_line(dimm.join(file));
                    if !value.is_empty() {
                        module[key] = json!(value);
                    }
                }
                if let Ok(size) = first_line(dimm.join("size_mb")).parse::<u64>()
                    && let Some(size) = size.checked_mul(1024 * 1024)
                {
                    module["size_bytes"] = json!(size);
                }
                modules.push(module);
            }
        }
    }
    memory["module_detail_note"] = json!(if modules.is_empty() {
        "RAM brand, configuration, frequency, and CAS latency were not exposed through readable SMBIOS or EDAC sysfs data."
    } else {
        "RAM module details are best-effort from readable SMBIOS or EDAC sysfs data; CAS latency usually requires SPD access."
    });
    memory["modules"] = json!(modules);
    memory
}

fn le16(raw: &[u8], offset: usize) -> u16 {
    raw.get(offset..offset + 2)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u16::from_le_bytes)
        .unwrap_or(0)
}

fn le32(raw: &[u8], offset: usize) -> u32 {
    raw.get(offset..offset + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .unwrap_or(0)
}

fn dmi_string(raw: &[u8], length: usize, index: u8) -> String {
    if index == 0 {
        return String::new();
    }
    raw.get(length..)
        .and_then(|strings| {
            strings
                .split(|byte| *byte == 0)
                .take_while(|string| !string.is_empty())
                .nth(index as usize - 1)
        })
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_owned())
        .unwrap_or_default()
}

fn memory_module(raw: &[u8]) -> Option<Value> {
    if raw.len() < 0x1b
        || raw[0] != 17
        || usize::from(raw[1]) < 0x1b
        || usize::from(raw[1]) > raw.len()
    {
        return None;
    }
    let length = usize::from(raw[1]);
    let fields = &raw[..length];
    let mut module = json!({"source":"smbios_type_17","cas_latency":null,
        "cas_latency_note":"Not exposed by SMBIOS type 17; requires readable SPD timing data on most systems."});
    let size = le16(fields, 0x0c);
    let bytes = match size {
        0 | 0xffff => 0,
        0x7fff => u64::from(le32(fields, 0x1c) & 0x7fffffff) * 1024 * 1024,
        size if size & 0x8000 != 0 => u64::from(size & 0x7fff) * 1024,
        size => u64::from(size) * 1024 * 1024,
    };
    if bytes > 0 {
        module["size_bytes"] = json!(bytes);
    }
    let form = match fields[0x0e] {
        3 => "SIMM",
        4 => "SIP",
        5 => "Chip",
        6 => "DIP",
        7 => "ZIP",
        8 => "Proprietary Card",
        9 => "DIMM",
        10 => "TSOP",
        11 => "Row of chips",
        12 => "RIMM",
        13 => "SODIMM",
        14 => "SRIMM",
        15 => "FB-DIMM",
        _ => "",
    };
    if !form.is_empty() {
        module["form_factor"] = json!(form);
    }
    let kind = memory_type(fields[0x12]);
    if !kind.is_empty() {
        module["type"] = json!(kind);
    }
    for (offset, extended, key) in [
        (0x15, 0x54, "speed_mhz"),
        (0x20, 0x58, "configured_speed_mhz"),
    ] {
        let speed = le16(fields, offset);
        let speed = if speed == 0xffff {
            le32(fields, extended)
        } else {
            u32::from(speed)
        };
        if speed > 0 {
            module[key] = json!(speed);
        }
    }
    for (offset, key) in [
        (0x10, "locator"),
        (0x11, "bank_locator"),
        (0x17, "brand"),
        (0x1a, "part_number"),
    ] {
        let value = dmi_string(raw, length, fields[offset]);
        if !value.is_empty() {
            module[key] = json!(value);
        }
    }
    Some(module)
}

fn memory_type(kind: u8) -> &'static str {
    match kind {
        3 => "DRAM",
        4 => "EDRAM",
        5 => "VRAM",
        6 => "SRAM",
        7 => "RAM",
        8 => "ROM",
        9 => "Flash",
        10 => "EEPROM",
        11 => "FEPROM",
        12 => "EPROM",
        13 => "CDRAM",
        14 => "3DRAM",
        15 => "SDRAM",
        16 => "SGRAM",
        17 => "RDRAM",
        18 => "DDR",
        19 => "DDR2",
        20 => "DDR2 FB-DIMM",
        24 => "DDR3",
        25 => "FBD2",
        26 => "DDR4",
        27 => "LPDDR",
        28 => "LPDDR2",
        29 => "LPDDR3",
        30 => "LPDDR4",
        31 => "Logical non-volatile device",
        32 => "HBM",
        33 => "HBM2",
        34 => "DDR5",
        35 => "LPDDR5",
        36 => "HBM3",
        _ => "",
    }
}

#[derive(Default)]
struct PciName {
    source: String,
    vendor: String,
    device: String,
    subsystem: String,
}

fn normalize_pci_id(value: &str) -> String {
    let value = value.trim().to_lowercase();
    let value = value.strip_prefix("0x").unwrap_or(&value);
    if value.is_empty() {
        String::new()
    } else {
        format!("{value:0>4}")
    }
}

fn pci_name(vendor: &str, device: &str, subvendor: &str, subdevice: &str) -> PciName {
    let vendor = normalize_pci_id(vendor);
    let device = normalize_pci_id(device);
    let subvendor = normalize_pci_id(subvendor);
    let subdevice = normalize_pci_id(subdevice);
    for path in [
        "/usr/share/hwdata/pci.ids",
        "/usr/share/misc/pci.ids",
        "/usr/share/pci.ids",
    ] {
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut result = PciName {
            source: path.into(),
            ..Default::default()
        };
        let mut target_vendor = false;
        let mut target_device = false;
        for line in BufReader::new(file.take(16 * 1024 * 1024))
            .lines()
            .map_while(Result::ok)
        {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let trimmed = line.trim();
            if !line.starts_with('\t') {
                if !result.vendor.is_empty() && !result.device.is_empty() {
                    return result;
                }
                let Some((id, name)) = trimmed.split_once(char::is_whitespace) else {
                    target_vendor = false;
                    continue;
                };
                target_vendor = normalize_pci_id(id) == vendor;
                target_device = false;
                if target_vendor {
                    result.vendor = name.trim().into();
                }
            } else if target_vendor && !line.starts_with("\t\t") {
                if !result.device.is_empty() {
                    return result;
                }
                let Some((id, name)) = trimmed.split_once(char::is_whitespace) else {
                    target_device = false;
                    continue;
                };
                target_device = normalize_pci_id(id) == device;
                if target_device {
                    result.device = name.trim().into();
                    if subvendor.is_empty() || subdevice.is_empty() {
                        return result;
                    }
                }
            } else if target_device && line.starts_with("\t\t") {
                let mut parts = trimmed.split_whitespace();
                if let (Some(vendor), Some(device)) = (parts.next(), parts.next())
                    && normalize_pci_id(vendor) == subvendor
                    && normalize_pci_id(device) == subdevice
                {
                    result.subsystem = trimmed
                        .strip_prefix(vendor)
                        .unwrap_or("")
                        .trim_start()
                        .strip_prefix(device)
                        .unwrap_or("")
                        .trim()
                        .into();
                    return result;
                }
            }
        }
        if !result.vendor.is_empty() || !result.device.is_empty() {
            return result;
        }
    }
    PciName::default()
}

fn fallback_brand(vendor: &str) -> &'static str {
    match vendor {
        "0x10de" => "NVIDIA",
        "0x1002" | "0x1022" => "AMD",
        "0x8086" => "Intel",
        "0x1af4" => "Virtio",
        "0x1234" => "Bochs/QEMU",
        "0x15ad" => "VMware",
        "0x1414" => "Microsoft",
        _ => "",
    }
}

fn collect_gpu() -> Value {
    let mut gpus = Vec::new();
    for card in read_directory("/sys/class/drm") {
        if gpus.len() >= 16 {
            break;
        }
        let card_name = card.file_name().unwrap().to_string_lossy();
        if !card_name.starts_with("card") || card_name.contains('-') {
            continue;
        }
        let device = card.join("device");
        if !device.is_dir() {
            continue;
        }
        let vendor = first_line(device.join("vendor"));
        let device_id = first_line(device.join("device"));
        let subvendor = first_line(device.join("subsystem_vendor"));
        let subdevice = first_line(device.join("subsystem_device"));
        let name = pci_name(&vendor, &device_id, &subvendor, &subdevice);
        let brand = if name.vendor.is_empty() {
            fallback_brand(&vendor)
        } else {
            &name.vendor
        };
        let mut gpu = json!({"drm_card":card_name,"source":"drm_sysfs"});
        for (key, value) in [
            ("vendor_id", vendor.as_str()),
            ("device_id", device_id.as_str()),
            ("subsystem_vendor_id", subvendor.as_str()),
            ("subsystem_device_id", subdevice.as_str()),
            ("brand", brand),
            ("vendor_name", name.vendor.as_str()),
            ("device_name", name.device.as_str()),
            ("subsystem_name", name.subsystem.as_str()),
            ("name_source", name.source.as_str()),
        ] {
            if !value.is_empty() {
                gpu[key] = json!(value);
            }
        }
        let class = first_line(device.join("class"));
        if !class.is_empty() {
            gpu["pci_class"] = json!(class);
        }
        gpu["name"] = json!(if !name.device.is_empty() && !name.vendor.is_empty() {
            format!("{} {}", name.vendor, name.device)
        } else if !name.device.is_empty() {
            name.device.clone()
        } else if !name.vendor.is_empty() {
            format!("{} device {}", name.vendor, normalize_pci_id(&device_id))
        } else {
            card_name.into_owned()
        });
        if let Ok(driver) = fs::read_link(device.join("driver"))
            && let Some(driver) = driver.file_name()
        {
            gpu["driver"] = json!(driver.to_string_lossy());
        }
        if let Some(hwmon) = read_directory(device.join("hwmon")).first() {
            let mut telemetry = json!({});
            for (file, key) in [
                ("temp1_input", "temperature_millicelsius"),
                ("fan1_input", "fan_rpm"),
                ("power1_average", "power_microwatts"),
            ] {
                let value = first_line(hwmon.join(file));
                if !value.is_empty() {
                    telemetry[key] = json!(value);
                }
            }
            if telemetry
                .as_object()
                .is_some_and(|telemetry| !telemetry.is_empty())
            {
                gpu["telemetry"] = telemetry;
            }
        }
        gpus.push(gpu);
    }
    json!(gpus)
}

fn collect_storage() -> Value {
    let mut storage = json!({});
    #[cfg(unix)]
    if let Ok(stat) = nix::sys::statvfs::statvfs("/") {
        storage["root_total_bytes"] = json!(stat.blocks().saturating_mul(stat.fragment_size()));
        storage["root_free_bytes"] = json!(stat.blocks_free().saturating_mul(stat.fragment_size()));
        storage["root_available_bytes"] =
            json!(stat.blocks_available().saturating_mul(stat.fragment_size()));
    }
    let mut devices = Vec::new();
    for path in read_directory("/sys/block") {
        if devices.len() >= 24 {
            break;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with("loop") || name.starts_with("ram") {
            continue;
        }
        let mut device =
            json!({"name":name,"rotational":first_line(path.join("queue/rotational"))});
        if let Ok(sectors) = first_line(path.join("size")).parse::<u64>()
            && let Some(size) = sectors.checked_mul(512)
        {
            device["size_bytes"] = json!(size);
        }
        devices.push(device);
    }
    storage["block_devices"] = json!(devices);
    storage
}

fn collect_system() -> Value {
    let mut system = json!({});
    for key in ["product_name", "product_version", "board_vendor"] {
        let value = first_line(format!("/sys/class/dmi/id/{key}"));
        if !value.is_empty() {
            system[key] = json!(value);
        }
    }
    system
}

fn present_executables(names: &[&str]) -> Vec<String> {
    let Some(path) = env::var_os("PATH") else {
        return Vec::new();
    };
    let directories: Vec<_> = env::split_paths(&path).collect();
    names
        .iter()
        .filter(|name| {
            directories.iter().any(|directory| {
                let path = directory.join(name);
                let Ok(info) = fs::metadata(path) else {
                    return false;
                };
                if !info.is_file() {
                    return false;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    info.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                {
                    true
                }
            })
        })
        .map(|name| (*name).to_owned())
        .collect()
}

fn collect_software() -> Value {
    let mut software = json!({
        "package_managers":present_executables(&["apt","dnf","yum","pacman","zypper","apk","brew","flatpak","snap"]),
        "runtimes":present_executables(&["python3","python","node","npm","deno","bun","go","rustc","cargo","java","dotnet"]),
        "build_tools":present_executables(&["cc","gcc","g++","clang","clang++","cmake","make","ninja","pkg-config","git"]),
        "container_tools":present_executables(&["docker","podman","kubectl","nerdctl","lxc"])});
    for (variable, key) in [
        ("SHELL", "shell"),
        ("XDG_CURRENT_DESKTOP", "desktop"),
        ("XDG_SESSION_TYPE", "session_type"),
    ] {
        if let Ok(value) = env::var(variable) {
            software[key] = json!(value);
        }
    }
    software
}

fn collect_other() -> Value {
    let container_hints: Vec<_> = ["/.dockerenv", "/run/.containerenv"]
        .into_iter()
        .filter(|path| Path::new(path).exists())
        .collect();
    let mut other = json!({"virtualization_hint":first_line("/sys/class/dmi/id/product_name"),
        "container_hints":container_hints});
    if let Some(seconds) = first_line("/proc/uptime")
        .split_whitespace()
        .next()
        .and_then(|value| value.parse::<f64>().ok())
    {
        other["uptime_seconds"] = json!(seconds as u64);
    }
    let load = first_line("/proc/loadavg");
    for (value, key) in load.split_whitespace().take(3).zip([
        "load_average_1m",
        "load_average_5m",
        "load_average_15m",
    ]) {
        if let Ok(value) = value.parse::<f64>() {
            other[key] = json!(value);
        }
    }
    other
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_module_validates_formatted_boundary_and_extended_sizes() {
        let mut raw = vec![0; 32];
        raw[0] = 17;
        raw[1] = 32;
        raw[0x0c..0x0e].copy_from_slice(&0x7fffu16.to_le_bytes());
        raw[0x1c..0x20].copy_from_slice(&65536u32.to_le_bytes());
        assert_eq!(
            memory_module(&raw).unwrap()["size_bytes"],
            64u64 * 1024 * 1024 * 1024
        );
        raw[1] = 255;
        assert!(memory_module(&raw).is_none());
        assert_eq!(le32(&[0, 0, 0, 0x80], 0), 0x80000000);
    }
    #[tokio::test]
    async fn inspection_reads_real_local_resources() {
        let result = execute(CancellationToken::new()).await.unwrap();
        assert!(result["hardware"]["cpu"].is_object());
        assert!(result["hardware"]["gpu"].is_array());
        assert!(result["software"]["build_tools"].is_array());
        assert_eq!(result["os"]["type"], env::consts::OS);
    }
}
