use crate::protocol::{
    apply_frame_to_status, build_command_packet, build_frame, build_get_version_packet,
    take_frames, DeviceStatus, DumlDialect, DumlFrame, RawPacketParams, CMD_ID_GET_VERSION,
    CMD_SET_GENERAL, CMD_SET_MIC,
};
use crate::util::run_command_with_timeout;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{c_int, c_uchar, c_uint, c_void, CStr, CString};
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

pub const VENDOR_ID: u16 = 0x2CA3;
pub const PRODUCT_ID: u16 = 0x4011;
pub const PRODUCT_ID_MINI_2: u16 = 0x4015;
pub const PRODUCT_ID_MINI_2S: u16 = 0x4115;
pub const SUPPORTED_PRODUCT_IDS: &[u16] = &[PRODUCT_ID, PRODUCT_ID_MINI_2, PRODUCT_ID_MINI_2S];
pub const INTERFACE_NUM: c_int = 6;
pub const EP_OUT: c_uchar = 0x06;
pub const EP_IN: c_uchar = 0x86;

/// Closed HID command allowlist: only read-only paired TX queries (`0x59`, `0x5E`, `0x6A`) are permitted.
pub const SAFE_HID_COMMANDS: &[u8] = &[0x59, 0x5E, 0x6A];

pub const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/70-dji-mic.rules";
pub const LEGACY_UDEV_RULE_PATH: &str = "/etc/udev/rules.d/99-dji-mic.rules";
pub const UDEV_RULE_CONTENT: &str = include_str!("../70-dji-mic.rules");

pub const UDEV_INSTALL_ONELINER: &str = r#"sudo tee /etc/udev/rules.d/70-dji-mic.rules >/dev/null <<'EOF'
# DJI Mic Mini / Mini 2 / Mini 2S / Mic 2 / Mic 3 — non-root USB (libusb) and HID (/dev/hidraw*) access
# Uses rule priority 70 (< 73-seat-late.rules) so systemd-logind uaccess ACLs
# are attached automatically for the active local desktop session without world-writable permissions.
SUBSYSTEM=="usb", ATTR{idVendor}=="2ca3", ATTR{idProduct}=="4011", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="2ca3", ATTR{idProduct}=="4015", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="2ca3", ATTR{idProduct}=="4115", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="2ca3", ATTRS{idProduct}=="4011", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="2ca3", ATTRS{idProduct}=="4015", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="2ca3", ATTRS{idProduct}=="4115", MODE="0660", TAG+="uaccess"
EOF
sudo rm -f /etc/udev/rules.d/99-dji-mic.rules && sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=2ca3 && sudo udevadm trigger --subsystem-match=hidraw"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbSysfsInfo {
    pub present: bool,
    pub vid_pid: String,
    pub sysfs_path: String,
    pub bus_num: i32,
    pub dev_num: i32,
    pub port_path: String,
    pub usb_version: String,
    pub speed_mbps: String,
    pub max_power: String,
    pub manufacturer: String,
    pub product: String,
    pub usb_serial: String,
    pub hidraw_node: String,
    pub hid_phys: String,
    pub usbfs_node: String,
}

impl Default for UsbSysfsInfo {
    fn default() -> Self {
        Self {
            present: false,
            vid_pid: "2ca3:4011".to_string(),
            sysfs_path: String::new(),
            bus_num: 0,
            dev_num: 0,
            port_path: String::new(),
            usb_version: String::new(),
            speed_mbps: String::new(),
            max_power: String::new(),
            manufacturer: String::new(),
            product: String::new(),
            usb_serial: String::new(),
            hidraw_node: String::new(),
            hid_phys: String::new(),
            usbfs_node: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UdevStatus {
    pub rule_path: String,
    pub rule_installed: bool,
    pub rule_content_valid: bool,
    pub usbfs_node: String,
    pub usbfs_writable: bool,
    pub hidraw_node: String,
    pub hidraw_writable: bool,
    pub ready: bool,
    pub summary: String,
    pub install_command: String,
}

impl Default for UdevStatus {
    fn default() -> Self {
        Self {
            rule_path: UDEV_RULE_PATH.to_string(),
            rule_installed: false,
            rule_content_valid: false,
            usbfs_node: String::new(),
            usbfs_writable: false,
            hidraw_node: String::new(),
            hidraw_writable: false,
            ready: false,
            summary: "Checking udev status...".to_string(),
            install_command: UDEV_INSTALL_ONELINER.to_string(),
        }
    }
}

fn read_trimmed(p: &Path) -> String {
    fs::read_to_string(p)
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub fn get_usb_sysfs_info() -> UsbSysfsInfo {
    let mut info = UsbSysfsInfo::default();
    let usb_root = Path::new("/sys/bus/usb/devices");
    let Ok(entries) = fs::read_dir(usb_root) else {
        return info;
    };

    for entry in entries.flatten() {
        let dev_dir = entry.path();
        if !dev_dir.is_dir() {
            continue;
        }
        let vid = read_trimmed(&dev_dir.join("idVendor")).to_lowercase();
        let pid = read_trimmed(&dev_dir.join("idProduct")).to_lowercase();
        if vid == "2ca3" && SUPPORTED_PRODUCT_IDS.iter().any(|p| format!("{:04x}", p) == pid) {
            info.present = true;
            info.vid_pid = format!("2ca3:{pid}");
            info.sysfs_path = fs::canonicalize(&dev_dir)
                .unwrap_or_else(|_| dev_dir.clone())
                .to_string_lossy()
                .to_string();
            info.port_path = entry.file_name().to_string_lossy().to_string();
            info.bus_num = read_trimmed(&dev_dir.join("busnum")).parse().unwrap_or(0);
            info.dev_num = read_trimmed(&dev_dir.join("devnum")).parse().unwrap_or(0);
            info.usb_version = read_trimmed(&dev_dir.join("version"));
            let spd = read_trimmed(&dev_dir.join("speed"));
            info.speed_mbps = if spd.is_empty() {
                String::new()
            } else {
                format!("{} Mbps", spd)
            };
            info.max_power = read_trimmed(&dev_dir.join("bMaxPower"));
            info.manufacturer = read_trimmed(&dev_dir.join("manufacturer"));
            info.product = read_trimmed(&dev_dir.join("product"));
            info.usb_serial = read_trimmed(&dev_dir.join("serial"));
            if info.bus_num > 0 && info.dev_num > 0 {
                info.usbfs_node = format!("/dev/bus/usb/{:03}/{:03}", info.bus_num, info.dev_num);
            }

            if let Ok(sub_entries) = fs::read_dir(&dev_dir) {
                for sub in sub_entries.flatten() {
                    let sub_path = sub.path();
                    if let Ok(sub2_entries) = fs::read_dir(&sub_path) {
                        for sub2 in sub2_entries.flatten() {
                            let p2 = sub2.path();
                            let hidraw_dir = p2.join("hidraw");
                            if hidraw_dir.is_dir() {
                                if let Ok(hr_entries) = fs::read_dir(&hidraw_dir) {
                                    for hr in hr_entries.flatten() {
                                        info.hidraw_node = format!(
                                            "/dev/{}",
                                            hr.file_name().to_string_lossy()
                                        );
                                    }
                                }
                                let uev = p2.join("uevent");
                                if uev.is_file() {
                                    for line in read_trimmed(&uev).lines() {
                                        if let Some(rest) = line.strip_prefix("HID_PHYS=") {
                                            info.hid_phys = rest.to_string();
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            break;
        }
    }
    info
}

fn check_node_writable(path: &str) -> bool {
    if path.is_empty() || !Path::new(path).exists() {
        return false;
    }
    let Ok(c_path) = CString::new(path) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

pub fn check_udev_status(usb_info: Option<&UsbSysfsInfo>) -> UdevStatus {
    let owned_info;
    let info = match usb_info {
        Some(i) => i,
        None => {
            owned_info = get_usb_sysfs_info();
            &owned_info
        }
    };

    let mut st = UdevStatus::default();
    let rpath = Path::new(UDEV_RULE_PATH);
    st.rule_installed = rpath.exists();
    let mut legacy_or_incomplete = false;
    if st.rule_installed {
        if let Ok(txt) = fs::read_to_string(rpath) {
            let lower = txt.to_lowercase();
            let has_ids = lower.contains("2ca3")
                && lower.contains("4011")
                && lower.contains("4015")
                && lower.contains("4115");
            let has_0660 = lower.contains("0660");
            let has_0666 = lower.contains("0666");
            let has_hidraw = lower.contains("hidraw");
            st.rule_content_valid = has_ids && has_0660 && !has_0666 && has_hidraw;
            legacy_or_incomplete = has_ids && !st.rule_content_valid;
        }
    }

    st.usbfs_node = info.usbfs_node.clone();
    st.hidraw_node = info.hidraw_node.clone();
    if info.present {
        st.usbfs_writable = check_node_writable(&info.usbfs_node);
        st.hidraw_writable =
            info.hidraw_node.is_empty() || check_node_writable(&info.hidraw_node);
    }

    if st.rule_installed && st.rule_content_valid {
        if info.present && (!st.usbfs_writable || !st.hidraw_writable) {
            st.ready = false;
            st.summary = "Rule installed, but USB/HID node is not writable yet (run `sudo udevadm trigger` or replug receiver)".to_string();
        } else {
            st.ready = true;
            st.summary = if info.present {
                "udev rule installed (0660 + uaccess) & USB/HID permissions verified".to_string()
            } else {
                "udev rule installed (0660 + uaccess) & ready".to_string()
            };
        }
    } else if legacy_or_incomplete {
        st.ready = false;
        st.summary = format!(
            "{} uses legacy MODE=\"0666\" or lacks hidraw rule — install hardened 0660 + uaccess rule",
            UDEV_RULE_PATH
        );
    } else if Path::new(LEGACY_UDEV_RULE_PATH).exists() {
        st.ready = false;
        st.summary = format!(
            "Legacy {} runs after 73-seat-late.rules (breaking uaccess ACLs) — migrate to {}",
            LEGACY_UDEV_RULE_PATH, UDEV_RULE_PATH
        );
    } else if info.present && st.usbfs_writable {
        st.ready = false;
        st.summary = format!(
            "Temporary session access active, but {} is missing",
            UDEV_RULE_PATH
        );
    } else {
        st.ready = false;
        st.summary = format!(
            "udev rule missing ({}) — required for non-root USB telemetry",
            UDEV_RULE_PATH
        );
    }

    st
}

pub fn install_udev_rule_as_root() -> (bool, String) {
    if unsafe { libc::geteuid() } != 0 {
        return (
            false,
            format!(
                "Root privileges required to write {}. Run:\n  sudo dji-mic udev --install\nor:\n  {}",
                UDEV_RULE_PATH, UDEV_INSTALL_ONELINER
            ),
        );
    }

    if let Err(e) = fs::write(UDEV_RULE_PATH, UDEV_RULE_CONTENT) {
        return (false, format!("Failed to write {}: {}", UDEV_RULE_PATH, e));
    }
    if let Err(e) = fs::set_permissions(UDEV_RULE_PATH, fs::Permissions::from_mode(0o644)) {
        return (
            false,
            format!("Failed to set permissions on {}: {}", UDEV_RULE_PATH, e),
        );
    }
    if Path::new(LEGACY_UDEV_RULE_PATH).exists() {
        let _ = fs::remove_file(LEGACY_UDEV_RULE_PATH);
    }

    let timeout = Duration::from_secs(5);
    let _ = run_command_with_timeout("udevadm", &["control", "--reload-rules"], timeout);
    let _ = run_command_with_timeout(
        "udevadm",
        &[
            "trigger",
            "--subsystem-match=usb",
            "--attr-match=idVendor=2ca3",
        ],
        timeout,
    );
    let _ = run_command_with_timeout(
        "udevadm",
        &["trigger", "--subsystem-match=hidraw"],
        timeout,
    );

    (
        true,
        format!(
            "Installed {} (0660 + uaccess) and reloaded udev rules successfully.",
            UDEV_RULE_PATH
        ),
    )
}

pub fn query_hid_service_info(hidraw_node: &str) -> BTreeMap<String, i32> {
    let mut result = BTreeMap::new();
    if hidraw_node.is_empty() || !Path::new(hidraw_node).exists() {
        return result;
    }

    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(hidraw_node)
    else {
        return result;
    };

    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();

    let mut drain = [0u8; 64];
    unsafe {
        while libc::read(fd, drain.as_mut_ptr() as *mut c_void, 64) > 0 {}
    }

    for &cmd in &[0x59u8, 0x6Au8] {
        if !SAFE_HID_COMMANDS.contains(&cmd) {
            continue;
        }
        let mut req = [0u8; 64];
        req[0] = 0x55;
        req[1] = cmd;
        let written = unsafe { libc::write(fd, req.as_ptr() as *const c_void, 64) };
        if written < 0 {
            continue;
        }

        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, 80) };
        if pr > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut resp = [0u8; 64];
            let n = unsafe { libc::read(fd, resp.as_mut_ptr() as *mut c_void, 64) };
            if n >= 4 && resp[0] == 0x55 && resp[1] == cmd {
                if cmd == 0x59 {
                    result.insert("paired_tx_count".to_string(), resp[3] as i32);
                } else if cmd == 0x6A {
                    result.insert("active_tx_index".to_string(), resp[2] as i32);
                }
            }
        }
    }

    result
}

// libusb-1.0 FFI bindings
#[allow(non_camel_case_types)]
type libusb_context = c_void;
#[allow(non_camel_case_types)]
type libusb_device_handle = c_void;

#[link(name = "usb-1.0")]
extern "C" {
    fn libusb_init(ctx: *mut *mut libusb_context) -> c_int;
    fn libusb_exit(ctx: *mut libusb_context);
    fn libusb_open_device_with_vid_pid(
        ctx: *mut libusb_context,
        vendor_id: u16,
        product_id: u16,
    ) -> *mut libusb_device_handle;
    fn libusb_close(dev_handle: *mut libusb_device_handle);
    fn libusb_set_auto_detach_kernel_driver(
        dev_handle: *mut libusb_device_handle,
        enable: c_int,
    ) -> c_int;
    fn libusb_claim_interface(
        dev_handle: *mut libusb_device_handle,
        interface_number: c_int,
    ) -> c_int;
    fn libusb_set_interface_alt_setting(
        dev_handle: *mut libusb_device_handle,
        interface_number: c_int,
        alternate_setting: c_int,
    ) -> c_int;
    fn libusb_release_interface(
        dev_handle: *mut libusb_device_handle,
        interface_number: c_int,
    ) -> c_int;
    fn libusb_bulk_transfer(
        dev_handle: *mut libusb_device_handle,
        endpoint: c_uchar,
        data: *mut c_uchar,
        length: c_int,
        actual_length: *mut c_int,
        timeout: c_uint,
    ) -> c_int;
    fn libusb_strerror(errcode: c_int) -> *const libc::c_char;
}

const LIBUSB_ERROR_ACCESS: c_int = -3;
const LIBUSB_ERROR_NO_DEVICE: c_int = -4;
const LIBUSB_ERROR_TIMEOUT: c_int = -7;

fn usb_strerror(rc: c_int) -> String {
    unsafe {
        let p = libusb_strerror(rc);
        if p.is_null() {
            format!("libusb error {}", rc)
        } else {
            CStr::from_ptr(p).to_string_lossy().to_string()
        }
    }
}

pub struct RawCommandRequest<'a> {
    pub cmd_set: u8,
    pub cmd_id: u8,
    pub payload: &'a [u8],
    pub dialect: Option<DumlDialect>,
    pub sender: u8,
    pub receiver: u8,
    pub pack_type: u8,
}

pub struct DjiMicDevice {
    ctx: *mut libusb_context,
    handle: *mut libusb_device_handle,
    claimed: bool,
    product_id: u16,
    interface_num: c_int,
    ep_out: c_uchar,
    ep_in: c_uchar,
    alt_setting: Option<c_int>,
    rx_buf: Vec<u8>,
    seq: u16,
    pub status: DeviceStatus,
}

unsafe impl Send for DjiMicDevice {}

impl Default for DjiMicDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl DjiMicDevice {
    pub fn new() -> Self {
        Self {
            ctx: ptr::null_mut(),
            handle: ptr::null_mut(),
            claimed: false,
            product_id: PRODUCT_ID,
            interface_num: INTERFACE_NUM,
            ep_out: EP_OUT,
            ep_in: EP_IN,
            alt_setting: None,
            rx_buf: Vec::new(),
            seq: 1,
            status: DeviceStatus::default(),
        }
    }

    pub fn is_open(&self) -> bool {
        !self.handle.is_null() && self.claimed
    }

    fn next_seq(&mut self) -> u16 {
        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        self.seq
    }

    pub fn open(&mut self) -> Result<(), String> {
        if self.is_open() {
            return Ok(());
        }

        unsafe {
            let mut ctx: *mut libusb_context = ptr::null_mut();
            let rc = libusb_init(&mut ctx);
            if rc != 0 {
                return Err(format!("libusb_init failed: {}", usb_strerror(rc)));
            }
            self.ctx = ctx;

            let mut handle = ptr::null_mut();
            let mut opened_pid = PRODUCT_ID;
            for &pid in SUPPORTED_PRODUCT_IDS {
                let h = libusb_open_device_with_vid_pid(self.ctx, VENDOR_ID, pid);
                if !h.is_null() {
                    handle = h;
                    opened_pid = pid;
                    break;
                }
            }
            if handle.is_null() {
                let sysfs = get_usb_sysfs_info();
                self.close();
                if sysfs.present {
                    return Err(format!(
                        "Permission denied opening DJI Mic ({}) — install udev rule: {}",
                        sysfs.usbfs_node, UDEV_RULE_PATH
                    ));
                }
                return Err(
                    "DJI Mic Mini / Mini 2 USB-C Receiver (2ca3:4011/4015/4115) not found."
                        .to_string(),
                );
            }
            self.handle = handle;
            self.product_id = opened_pid;
            if opened_pid == PRODUCT_ID {
                self.interface_num = 6;
                self.ep_out = 0x06;
                self.ep_in = 0x86;
                self.alt_setting = None;
            } else {
                // Mic Mini 2 / Mini 2S receivers expose vendor bulk on Interface 4
                // with Alternate Setting 1 (EP 0x04 OUT / 0x84 IN).
                self.interface_num = 4;
                self.ep_out = 0x04;
                self.ep_in = 0x84;
                self.alt_setting = Some(1);
            }
            let _ = libusb_set_auto_detach_kernel_driver(self.handle, 1);

            let rc = libusb_claim_interface(self.handle, self.interface_num);
            if rc != 0 {
                let msg = usb_strerror(rc);
                self.close();
                if rc == LIBUSB_ERROR_ACCESS {
                    return Err(format!(
                        "Access denied claiming USB Interface {}: {}",
                        self.interface_num, msg
                    ));
                }
                return Err(format!(
                    "Failed to claim USB Interface {}: {}",
                    self.interface_num, msg
                ));
            }
            if let Some(alt) = self.alt_setting {
                let arc = libusb_set_interface_alt_setting(self.handle, self.interface_num, alt);
                if arc != 0 {
                    let msg = usb_strerror(arc);
                    self.close();
                    return Err(format!(
                        "Failed to select USB Interface {} Alternate Setting {}: {}",
                        self.interface_num, alt, msg
                    ));
                }
            }
            self.claimed = true;
            self.status.connected = true;
            self.status.transport = "usb".to_string();
        }

        let _ = self.poll_frames(80);
        let _ = self.query_rx_version();
        Ok(())
    }

    pub fn close(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                if self.claimed {
                    let _ = libusb_release_interface(self.handle, self.interface_num);
                    self.claimed = false;
                }
                libusb_close(self.handle);
                self.handle = ptr::null_mut();
            }
            if !self.ctx.is_null() {
                libusb_exit(self.ctx);
                self.ctx = ptr::null_mut();
            }
        }
        self.status.connected = false;
    }

    pub fn write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize, String> {
        if !self.is_open() {
            return Err("DJI Mic Mini is not open".to_string());
        }
        let len_c = c_int::try_from(data.len())
            .map_err(|_| "Bulk write payload exceeds c_int::MAX".to_string())?;
        let mut stack_buf = [0u8; 256];
        let mut heap_buf;
        let ptr_mut = if data.len() <= stack_buf.len() {
            stack_buf[..data.len()].copy_from_slice(data);
            stack_buf.as_mut_ptr()
        } else {
            heap_buf = data.to_vec();
            heap_buf.as_mut_ptr()
        };

        let mut transferred: c_int = 0;
        let rc = unsafe {
            libusb_bulk_transfer(
                self.handle,
                self.ep_out,
                ptr_mut,
                len_c,
                &mut transferred,
                timeout_ms,
            )
        };
        if rc == LIBUSB_ERROR_NO_DEVICE {
            self.close();
            return Err("DJI Mic Mini disconnected during write".to_string());
        }
        if rc != 0 {
            return Err(format!("Bulk write failed: {}", usb_strerror(rc)));
        }
        if transferred < 0 {
            return Ok(0);
        }
        Ok(transferred as usize)
    }

    pub fn poll_frames(&mut self, timeout_ms: u32) -> Result<Vec<DumlFrame>, String> {
        if !self.is_open() {
            return Err("DJI Mic Mini is not open".to_string());
        }
        let mut buf = [0u8; 512];
        let mut transferred: c_int = 0;
        let rc = unsafe {
            libusb_bulk_transfer(
                self.handle,
                self.ep_in,
                buf.as_mut_ptr(),
                buf.len() as c_int,
                &mut transferred,
                timeout_ms,
            )
        };
        if rc == LIBUSB_ERROR_NO_DEVICE {
            self.close();
            return Err("DJI Mic Mini disconnected".to_string());
        }
        if rc != 0 && rc != LIBUSB_ERROR_TIMEOUT {
            return Ok(Vec::new());
        }
        if transferred > 0 {
            let n = (transferred as usize).min(buf.len());
            self.rx_buf.extend_from_slice(&buf[..n]);
        }
        let frames = take_frames(&mut self.rx_buf);
        for f in &frames {
            apply_frame_to_status(f, &mut self.status);
        }
        Ok(frames)
    }

    pub fn query_rx_version(&mut self) -> bool {
        let dialects = match self.status.dialect {
            DumlDialect::V1 => [DumlDialect::V1, DumlDialect::V2],
            DumlDialect::V2 => [DumlDialect::V2, DumlDialect::V1],
        };
        for d in dialects {
            let seq = self.next_seq();
            let pkt = build_get_version_packet(seq, d);
            if self.write(&pkt, 150).is_err() {
                continue;
            }
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                if let Ok(frames) = self.poll_frames(50) {
                    for f in frames {
                        if f.cmd_set == CMD_SET_GENERAL && f.cmd_id == CMD_ID_GET_VERSION {
                            return true;
                        }
                    }
                } else {
                    break;
                }
            }
        }
        false
    }

    pub fn collect_snapshot(&mut self, duration_ms: u64) -> DeviceStatus {
        let deadline = Instant::now() + Duration::from_millis(duration_ms);
        while Instant::now() < deadline {
            let _ = self.poll_frames(40);
            if self.status.heartbeat_count >= 1
                && self
                    .status
                    .rx
                    .as_ref()
                    .and_then(|r| r.serial.as_ref())
                    .is_some()
            {
                break;
            }
        }
        self.status.clone()
    }

    pub fn set_setting(
        &mut self,
        setting: &str,
        value: &str,
        tx_unit: Option<i32>,
    ) -> Result<bool, String> {
        if self.status.heartbeat_count == 0 {
            let _ = self.poll_frames(150);
        }
        let dialects = match self.status.dialect {
            DumlDialect::V1 => [DumlDialect::V1, DumlDialect::V2],
            DumlDialect::V2 => [DumlDialect::V2, DumlDialect::V1],
        };

        let mut acked = false;
        for d in dialects {
            let seq = self.next_seq();
            let pkt = build_command_packet(setting, value, seq, d, tx_unit)?;
            self.write(&pkt, 200)?;

            let deadline = Instant::now() + Duration::from_millis(280);
            while Instant::now() < deadline {
                let frames = self.poll_frames(40)?;
                for f in frames {
                    if f.cmd_set == CMD_SET_MIC && f.seq == seq {
                        acked = true;
                        break;
                    }
                }
                if acked {
                    break;
                }
            }
            if acked {
                break;
            }
        }

        let settle_deadline = Instant::now() + Duration::from_millis(320);
        while Instant::now() < settle_deadline {
            let _ = self.poll_frames(45);
        }
        Ok(acked)
    }

    pub fn send_raw_command(&mut self, req: &RawCommandRequest<'_>) -> Result<Vec<DumlFrame>, String> {
        let d = req.dialect.unwrap_or(self.status.dialect);
        let seq = self.next_seq();
        let pkt = build_frame(&RawPacketParams {
            cmd_set: req.cmd_set,
            cmd_id: req.cmd_id,
            payload: req.payload,
            seq,
            dialect: d,
            sender: req.sender,
            receiver: req.receiver,
            pack_type: req.pack_type,
        });
        self.write(&pkt, 200)?;
        let mut replies = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            let frames = self.poll_frames(50)?;
            replies.extend(frames);
            thread::sleep(Duration::from_millis(10));
        }
        Ok(replies)
    }
}

impl Drop for DjiMicDevice {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_hid_commands_allowlist() {
        assert_eq!(SAFE_HID_COMMANDS, &[0x59, 0x5E, 0x6A]);
        // Factory reset (0x55) and power off (0x52) must never be permitted.
        assert!(!SAFE_HID_COMMANDS.contains(&0x55));
        assert!(!SAFE_HID_COMMANDS.contains(&0x52));
    }

    #[test]
    fn test_udev_rule_content_hardened_to_0660_uaccess() {
        assert_eq!(UDEV_RULE_PATH, "/etc/udev/rules.d/70-dji-mic.rules");
        assert!(UDEV_RULE_CONTENT.contains("2ca3"));
        assert!(UDEV_RULE_CONTENT.contains("4011"));
        assert!(UDEV_RULE_CONTENT.contains("4015"));
        assert!(UDEV_RULE_CONTENT.contains("4115"));
        assert!(UDEV_RULE_CONTENT.contains("MODE=\"0660\""));
        assert!(UDEV_RULE_CONTENT.contains("TAG+=\"uaccess\""));
        assert!(UDEV_RULE_CONTENT.contains("SUBSYSTEM==\"hidraw\""));
        assert!(!UDEV_RULE_CONTENT.contains("0666"));

        assert!(UDEV_INSTALL_ONELINER.contains("/etc/udev/rules.d/70-dji-mic.rules"));
        assert!(UDEV_INSTALL_ONELINER.contains("rm -f /etc/udev/rules.d/99-dji-mic.rules"));
        assert!(UDEV_INSTALL_ONELINER.contains("MODE=\"0660\""));
        assert!(!UDEV_INSTALL_ONELINER.contains("0666"));
    }

    #[test]
    fn test_next_seq_wraps_safely_from_u16_max() {
        let mut dev = DjiMicDevice::new();
        dev.seq = u16::MAX;
        assert_eq!(dev.next_seq(), 1);
    }
}
