use crate::protocol::{
    apply_ble_frame_to_status, build_ble_command_packet, take_frames, DeviceStatus, DumlDialect,
    RxInfo, TxInfo, BLE_CHAR_UUID,
};
use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const BLUEZ_SERVICE: &str = "org.bluez";
const OBJ_MANAGER_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const GATT_CHAR_IFACE: &str = "org.bluez.GattCharacteristic1";

type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;
type ManagedObjects = HashMap<OwnedObjectPath, Interfaces>;

#[derive(Debug, Clone)]
struct BleCandidate {
    path: String,
    name: String,
    address: String,
    connected: bool,
    paired: bool,
}

fn prop_string(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
}

fn prop_bool(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    map.get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| bool::try_from(v).ok())
}

fn prop_vec_string(map: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
    map.get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .unwrap_or_default()
}

fn managed_objects(conn: &Connection) -> Result<ManagedObjects, String> {
    let msg = conn
        .call_method(
            Some(BLUEZ_SERVICE),
            "/",
            Some(OBJ_MANAGER_IFACE),
            "GetManagedObjects",
            &(),
        )
        .map_err(|e| format!("BlueZ D-Bus error: {e}"))?;
    msg.body()
        .deserialize::<ManagedObjects>()
        .map_err(|e| format!("Failed to decode BlueZ objects: {e}"))
}

fn adapter_path(objects: &ManagedObjects) -> Option<String> {
    objects.iter().find_map(|(path, ifaces)| {
        if ifaces.contains_key(ADAPTER_IFACE) {
            Some(path.to_string())
        } else {
            None
        }
    })
}

fn is_dji_mic_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("dji mic") || lower.contains("dji mic")
}

fn collect_candidates(
    objects: &ManagedObjects,
    wanted_address: Option<&str>,
) -> Vec<BleCandidate> {
    let mut out = Vec::new();
    for (path, ifaces) in objects {
        let Some(dev) = ifaces.get(DEVICE_IFACE) else {
            continue;
        };
        let name = prop_string(dev, "Name")
            .or_else(|| prop_string(dev, "Alias"))
            .unwrap_or_default();
        if !is_dji_mic_name(&name) {
            continue;
        }
        let address = prop_string(dev, "Address").unwrap_or_default();
        if let Some(wanted) = wanted_address {
            if !address.eq_ignore_ascii_case(wanted) {
                continue;
            }
        }
        out.push(BleCandidate {
            path: path.to_string(),
            name,
            address,
            connected: prop_bool(dev, "Connected").unwrap_or(false),
            paired: prop_bool(dev, "Paired").unwrap_or(false),
        });
    }
    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.paired.cmp(&a.paired))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Return the MAC address of a currently connected (or paired) DJI Mic Bluetooth device.
pub fn find_connected_dji_address(require_connected: bool) -> Option<String> {
    let conn = Connection::system().ok()?;
    let objects = managed_objects(&conn).ok()?;
    let candidates = collect_candidates(&objects, None);
    candidates
        .into_iter()
        .find(|c| !require_connected || c.connected)
        .map(|c| c.address)
}

fn read_battery_percentage(conn: &Connection, device_path: &str) -> Option<i32> {
    let proxy = Proxy::new(
        conn,
        BLUEZ_SERVICE,
        device_path,
        "org.bluez.Battery1",
    )
    .ok()?;
    let pct = proxy.get_property::<u8>("Percentage").ok()?;
    Some(pct as i32)
}

fn percent_to_gauge(pct: i32) -> i32 {
    match pct {
        95..=100 => 1,
        80..=94 => 2,
        65..=79 => 3,
        50..=64 => 4,
        35..=49 => 5,
        20..=34 => 6,
        _ => 7,
    }
}

fn parse_display_name(name: &str) -> String {
    match name.rsplit_once('-') {
        Some((base, suffix)) if !suffix.is_empty() && suffix.len() <= 8 => base.to_string(),
        _ => name.to_string(),
    }
}

fn is_fff4_char(uuid: &str) -> bool {
    let u = uuid.to_ascii_lowercase();
    u == BLE_CHAR_UUID || u == "fff4" || u.starts_with("0000fff4-")
}

fn find_char_path(
    conn: &Connection,
    device_path: &str,
) -> Result<Option<(String, HashMap<String, OwnedValue>)>, String> {
    let objects = managed_objects(conn)?;
    for (path, ifaces) in objects {
        let Some(ch) = ifaces.get(GATT_CHAR_IFACE) else {
            continue;
        };
        let path_str = path.to_string();
        if !path_str.starts_with(device_path) {
            continue;
        }
        let uuid = prop_string(ch, "UUID").unwrap_or_default();
        if is_fff4_char(&uuid) {
            return Ok(Some((path_str, ch.clone())));
        }
    }
    Ok(None)
}

pub struct BleDevice {
    conn: Connection,
    device_path: String,
    char_path: String,
    device_name: String,
    address: String,
    is_mini_2s: bool,
    classic: bool,
    write_without_response: bool,
    last_value: Vec<u8>,
    rx_buf: Vec<u8>,
    seq: u16,
    pub status: DeviceStatus,
}

impl BleDevice {
    pub fn connect_default() -> Result<Self, String> {
        Self::connect(None)
    }

    /// Connect to a DJI Mic transmitter over Bluetooth LE (GATT 0xFFF4).
    ///
    /// `wanted_address` may be a BlueZ MAC (`AA:BB:CC:DD:EE:FF`) when multiple
    /// transmitters are nearby. When omitted the first connected/paired DJI Mic
    /// device is selected, or BlueZ discovery is started briefly if none is known.
    pub fn connect(wanted_address: Option<&str>) -> Result<Self, String> {
        let conn = Connection::system().map_err(|e| format!("Bluetooth D-Bus unavailable: {e}"))?;
        let mut objects = managed_objects(&conn)?;
        let mut candidates = collect_candidates(&objects, wanted_address);

        if candidates.iter().all(|c| !c.connected) {
            if let Some(adapter) = adapter_path(&objects) {
                if let Ok(proxy) =
                    Proxy::new(&conn, BLUEZ_SERVICE, adapter.as_str(), ADAPTER_IFACE)
                {
                    let _ = proxy.call::<_, _, ()>("StartDiscovery", &());
                    thread::sleep(Duration::from_millis(2500));
                    let _ = proxy.call::<_, _, ()>("StopDiscovery", &());
                }
                objects = managed_objects(&conn)?;
                candidates = collect_candidates(&objects, wanted_address);
            }
        }

        let chosen = candidates
            .into_iter()
            .next()
            .ok_or_else(|| {
                "No DJI Mic Bluetooth LE device found (make sure the transmitter is paired/advertising in Bluetooth mode)."
                    .to_string()
            })?;

        if !chosen.connected {
            let proxy = Proxy::new(
                &conn,
                BLUEZ_SERVICE,
                chosen.path.as_str(),
                DEVICE_IFACE,
            )
            .map_err(|e| format!("BlueZ device proxy failed: {e}"))?;
            proxy
                .call::<_, _, ()>("Connect", &())
                .map_err(|e| format!("Failed to connect to {} over Bluetooth: {e}", chosen.name))?;
        }

        let mut char_info = None;
        for _ in 0..8 {
            if let Some(found) = find_char_path(&conn, &chosen.path)? {
                char_info = Some(found);
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        let Some((char_path, char_props)) = char_info else {
            // BlueZ often connects the transmitter's Classic BR/EDR profile
            // (HFP audio + SPP, e.g. after pairing in GNOME Settings). The
            // direct-BLE GATT characteristic is not exposed on that link, but
            // BlueZ still gives us device state and battery via Battery1.
            if let Some(dev) = Self::connect_classic(&conn, &chosen)? {
                return Ok(dev);
            }
            return Err(format!(
                "Bluetooth device {} connected but GATT characteristic {} was not resolved.",
                chosen.name, BLE_CHAR_UUID
            ));
        };
        let flags = prop_vec_string(&char_props, "Flags");
        let can_write_wwr = flags.iter().any(|f| f == "write-without-response");
        let can_write = flags.iter().any(|f| f == "write");
        let write_without_response = can_write_wwr || !can_write;

        let char_proxy = Proxy::new(
            &conn,
            BLUEZ_SERVICE,
            char_path.as_str(),
            GATT_CHAR_IFACE,
        )
        .map_err(|e| format!("BlueZ GATT proxy failed: {e}"))?;
        if let Err(e) = char_proxy.call::<_, _, ()>("StartNotify", &()) {
            let msg = e.to_string();
            if !msg.to_ascii_lowercase().contains("in progress") {
                // Keep going: some controllers already emit notifications after connect.
            }
        }
        drop(char_proxy);

        let display_name = parse_display_name(&chosen.name);
        let is_mini_2s = display_name.to_ascii_lowercase().contains("mini 2s");
        let status = DeviceStatus {
            connected: true,
            transport: "bluetooth".to_string(),
            bluetooth_device_name: Some(display_name.clone()),
            bluetooth_address: Some(chosen.address.clone()),
            bluetooth_classic: false,
            dialect: DumlDialect::V2,
            rx: Some(RxInfo {
                hardware_model: Some(display_name.clone()),
                product_name: Some(format!("{} (Bluetooth)", display_name)),
                bluetooth_id: Some(chosen.address.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut dev = Self {
            conn,
            device_path: chosen.path,
            char_path,
            device_name: display_name,
            address: chosen.address,
            is_mini_2s,
            classic: false,
            write_without_response,
            last_value: Vec::new(),
            rx_buf: Vec::new(),
            seq: 1,
            status,
        };

        // Wait briefly for the initial notification so a newly connected
        // transmitter immediately reports battery/firmware in the UI.
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline && dev.status.heartbeat_count == 0 {
            let _ = dev.poll_frames(80);
            if dev.status.heartbeat_count > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(60));
        }
        Ok(dev)
    }

    fn connect_classic(conn: &Connection, chosen: &BleCandidate) -> Result<Option<Self>, String> {
        let Some(pct) = read_battery_percentage(conn, &chosen.path) else {
            return Ok(None);
        };
        let display_name = parse_display_name(&chosen.name);
        let gauge = percent_to_gauge(pct);
        let rx = RxInfo {
            hardware_model: Some(display_name.clone()),
            product_name: Some(format!("{} (Bluetooth)", display_name)),
            bluetooth_id: Some(chosen.address.clone()),
            ..Default::default()
        };
        let tx = TxInfo {
            unit: 1,
            connected: true,
            product_name: Some(display_name.clone()),
            voice_tone: Some("standard".to_string()),
            battery: Some(gauge),
            battery_percent: Some(pct),
            charging: false,
            ..Default::default()
        };
        let status = DeviceStatus {
            connected: true,
            transport: "bluetooth".to_string(),
            bluetooth_device_name: Some(display_name.clone()),
            bluetooth_address: Some(chosen.address.clone()),
            bluetooth_classic: true,
            dialect: DumlDialect::V2,
            rx: Some(rx),
            tx: vec![Some(tx), None],
            ..Default::default()
        };
        Ok(Some(Self {
            conn: conn.clone(),
            device_path: chosen.path.clone(),
            char_path: String::new(),
            device_name: display_name,
            address: chosen.address.clone(),
            is_mini_2s: false,
            classic: true,
            write_without_response: false,
            last_value: Vec::new(),
            rx_buf: Vec::new(),
            seq: 1,
            status,
        }))
    }

    pub fn is_open(&self) -> bool {
        (self.classic || !self.char_path.is_empty()) && self.status.connected
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    fn next_seq(&mut self) -> u16 {
        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        self.seq
    }

    fn char_proxy(&self) -> Result<Proxy<'_>, String> {
        Proxy::new(
            &self.conn,
            BLUEZ_SERVICE,
            self.char_path.as_str(),
            GATT_CHAR_IFACE,
        )
        .map_err(|e| format!("BlueZ GATT proxy failed: {e}"))
    }

    fn device_proxy(&self) -> Result<Proxy<'_>, String> {
        Proxy::new(
            &self.conn,
            BLUEZ_SERVICE,
            self.device_path.as_str(),
            DEVICE_IFACE,
        )
        .map_err(|e| format!("BlueZ device proxy failed: {e}"))
    }

    pub fn write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize, String> {
        if self.classic {
            return Err(
                "Hardware settings are not available over a Bluetooth Classic (HFP/SPP) link. Use the USB receiver or connect via BLE GATT."
                    .to_string(),
            );
        }
        if !self.is_open() {
            return Err("DJI Mic Bluetooth device is not connected.".to_string());
        }
        let proxy = self.char_proxy()?;
        let write_type = if self.write_without_response {
            "command"
        } else {
            "request"
        };
        let mut options: HashMap<String, Value<'_>> = HashMap::new();
        options.insert("type".to_string(), Value::from(write_type));
        proxy
            .call_method("WriteValue", &(data, options))
            .map_err(|e| format!("Bluetooth GATT write failed: {e}"))?;
        Ok(data.len())
    }

    pub fn poll_frames(&mut self, timeout_ms: u32) -> Result<Vec<crate::protocol::DumlFrame>, String> {
        if self.classic {
            let still_connected = match self.device_proxy() {
                Ok(dev_proxy) => dev_proxy
                    .get_property::<bool>("Connected")
                    .unwrap_or(false),
                Err(_) => false,
            };
            if !still_connected {
                self.status.connected = false;
                return Err("DJI Mic Bluetooth device disconnected.".to_string());
            }
            if let Some(pct) = read_battery_percentage(&self.conn, &self.device_path) {
                if let Some(Some(tx)) = self.status.tx.first_mut() {
                    tx.battery_percent = Some(pct);
                    tx.battery = Some(percent_to_gauge(pct));
                    tx.connected = true;
                }
                self.status.connected = true;
            }
            if timeout_ms > 0 {
                thread::sleep(Duration::from_millis(timeout_ms.min(100) as u64));
            }
            return Ok(Vec::new());
        }
        if self.char_path.is_empty() {
            return Err("DJI Mic Bluetooth device is not connected.".to_string());
        }

        let still_connected = match self.device_proxy() {
            Ok(dev_proxy) => dev_proxy
                .get_property::<bool>("Connected")
                .unwrap_or(true),
            Err(_) => true,
        };
        if !still_connected {
            self.status.connected = false;
            return Err("DJI Mic Bluetooth device disconnected.".to_string());
        }

        let value = {
            let proxy = self.char_proxy()?;
            proxy
                .get_property::<Vec<u8>>("Value")
                .unwrap_or_default()
        };
        let changed = !value.is_empty() && value != self.last_value;
        if changed {
            self.rx_buf.extend_from_slice(&value);
            self.last_value = value;
        } else if timeout_ms > 0 {
            thread::sleep(Duration::from_millis(timeout_ms.min(100) as u64));
        }

        let frames = take_frames(&mut self.rx_buf);
        for f in &frames {
            apply_ble_frame_to_status(f, &mut self.status, &self.device_name, self.is_mini_2s);
        }
        Ok(frames)
    }

    pub fn collect_snapshot(&mut self, duration_ms: u64) -> DeviceStatus {
        if self.classic {
            let _ = self.poll_frames(0);
            return self.status.clone();
        }
        let deadline = Instant::now() + Duration::from_millis(duration_ms);
        while Instant::now() < deadline {
            let _ = self.poll_frames(40);
            if self.status.heartbeat_count >= 1 {
                break;
            }
        }
        self.status.clone()
    }

    pub fn set_setting(
        &mut self,
        setting: &str,
        value: &str,
        _tx_unit: Option<i32>,
    ) -> Result<bool, String> {
        if self.classic {
            return Err(
                "Hardware settings are not available over a Bluetooth Classic (HFP/SPP) link. Use the USB receiver or connect via BLE GATT."
                    .to_string(),
            );
        }
        if self.status.heartbeat_count == 0 {
            let _ = self.poll_frames(150);
        }
        let seq = self.next_seq();
        let pkt = build_ble_command_packet(setting, value, seq, self.is_mini_2s)?;
        self.write(&pkt, 200)?;

        let want = value.trim().to_lowercase();
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut matched = self
            .status
            .settings
            .get(setting)
            .map(|v| v == &want)
            .unwrap_or(false);
        while Instant::now() < deadline && !matched {
            let _ = self.poll_frames(40);
            matched = self
                .status
                .settings
                .get(setting)
                .map(|v| v == &want)
                .unwrap_or(false);
        }
        let settle = Instant::now() + Duration::from_millis(180);
        while Instant::now() < settle {
            let _ = self.poll_frames(40);
        }
        Ok(matched)
    }

    pub fn close(&mut self) {
        if !self.classic && !self.char_path.is_empty() && self.status.connected {
            if let Ok(proxy) = self.char_proxy() {
                let _ = proxy.call::<_, _, ()>("StopNotify", &());
            }
        }
        self.status.connected = false;
    }
}

impl Drop for BleDevice {
    fn drop(&mut self) {
        self.close();
    }
}
