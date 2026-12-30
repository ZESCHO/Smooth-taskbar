//! Razer Blade laptop fan control over Win32 HID feature reports (`hid.dll`).
//!
//! Only touches thermal/fan commands (`0x0D` class: `0x0d81`, `0x0d01`, `0x0d82`, `0x0d02`,
//! `0x0d85`). Never sends `0x0004` (device mode) and never opens Razer mice.
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::Duration;
use windows::core::{s, w, GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW,
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CR_SUCCESS,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

const RAZER_VID: u16 = 0x1532;
const TX_ID: u8 = 0x1F;
const REPORT_LEN: usize = 91; // 1-byte report ID (0x00) + 90-byte Razer packet
const MAX_ATTEMPTS: usize = 24;
const HIDP_STATUS_SUCCESS: i32 = 0x0011_0000;

/// Performance mode reported by the Blade EC (`0x0d82`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerfMode {
    Balanced,
    Performance,
    Custom,
    Silent,
    Battery,
    Hyperboost,
    Unknown(u8),
}

impl PerfMode {
    pub fn from_wire(v: u8) -> PerfMode {
        match v {
            0 => PerfMode::Balanced,
            2 => PerfMode::Performance,
            4 => PerfMode::Custom,
            5 => PerfMode::Silent,
            6 => PerfMode::Battery,
            7 => PerfMode::Hyperboost,
            x => PerfMode::Unknown(x),
        }
    }
    pub fn to_wire(self) -> u8 {
        match self {
            PerfMode::Balanced => 0,
            PerfMode::Performance => 2,
            PerfMode::Custom => 4,
            PerfMode::Silent => 5,
            PerfMode::Battery => 6,
            PerfMode::Hyperboost => 7,
            PerfMode::Unknown(x) => x,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            PerfMode::Balanced => "Balanced",
            PerfMode::Performance => "Performance",
            PerfMode::Custom => "Custom",
            PerfMode::Silent => "Silent",
            PerfMode::Battery => "Battery",
            PerfMode::Hyperboost => "Hyperboost",
            PerfMode::Unknown(_) => "Unknown",
        }
    }
}

/// Snapshot of a Razer Blade's fan state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanState {
    pub pid: u16,
    pub perf: PerfMode,
    pub manual: bool,
    pub rpm: u16,
    pub min_rpm: u16,
    pub max_rpm: u16,
    pub cpu_c: Option<u8>,
    pub gpu_c: Option<u8>,
}

/// Command sent to the background Razer fan worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Poll,
    SetAuto,
    SetManual(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExchangeErr {
    NotSupported,
    Io,
    Failed,
}

#[repr(C)]
struct HidAttributes {
    size: u32,
    vendor_id: u16,
    product_id: u16,
    version_number: u16,
}

#[repr(C)]
#[derive(Default)]
struct HidpCaps {
    usage: u16,
    usage_page: u16,
    input_report_byte_length: u16,
    output_report_byte_length: u16,
    feature_report_byte_length: u16,
    reserved: [u16; 17],
    number_link_collection_nodes: u16,
    number_input_button_caps: u16,
    number_input_value_caps: u16,
    number_input_data_indices: u16,
    number_output_button_caps: u16,
    number_output_value_caps: u16,
    number_output_data_indices: u16,
    number_feature_button_caps: u16,
    number_feature_value_caps: u16,
    number_feature_data_indices: u16,
}

struct HidApi {
    get_hid_guid: unsafe extern "system" fn(*mut GUID),
    get_attributes: unsafe extern "system" fn(HANDLE, *mut HidAttributes) -> u8,
    get_preparsed: unsafe extern "system" fn(HANDLE, *mut *mut c_void) -> u8,
    free_preparsed: unsafe extern "system" fn(*mut c_void) -> u8,
    get_caps: unsafe extern "system" fn(*mut c_void, *mut HidpCaps) -> i32,
    set_feature: unsafe extern "system" fn(HANDLE, *const u8, u32) -> u8,
    get_feature: unsafe extern "system" fn(HANDLE, *mut u8, u32) -> u8,
}

unsafe impl Send for HidApi {}
unsafe impl Sync for HidApi {}

fn hid_api() -> Option<&'static HidApi> {
    static API: OnceLock<Option<HidApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        type Any = unsafe extern "system" fn() -> isize;
        let m = LoadLibraryExW(w!("hid.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        Some(HidApi {
            get_hid_guid: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidD_GetHidGuid"))?),
            get_attributes: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidD_GetAttributes"))?),
            get_preparsed: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidD_GetPreparsedData"))?),
            free_preparsed: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidD_FreePreparsedData"))?),
            get_caps: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidP_GetCaps"))?),
            set_feature: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidD_SetFeature"))?),
            get_feature: std::mem::transmute::<Any, _>(GetProcAddress(m, s!("HidD_GetFeature"))?),
        })
    })
    .as_ref()
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Only open Razer Blade laptop PIDs, never mice/keyboards/headsets (`0x00xx`/`0x05xx`).
fn is_blade_pid(pid: u16) -> bool {
    (0x0200..=0x02FF).contains(&pid)
}

/// Safe manual RPM envelope per Blade chassis (`librazer`'s `FAN_RANGE_BY_PID`).
fn fan_range(pid: u16) -> (u16, u16) {
    match pid {
        0x026D => (4500, 5300),
        0x0268 | 0x026A | 0x026F | 0x0270 | 0x027A | 0x028C => (3500, 5000),
        0x026E | 0x0279 => (2300, 4300),
        0x0276 => (2000, 5400),
        _ => (2500, 5000),
    }
}

/// Clamp `rpm` to `min_rpm..=max_rpm` and round to the nearest 100-RPM step.
pub fn clamp_rpm(rpm: u16, min_rpm: u16, max_rpm: u16) -> u16 {
    let clamped = rpm.clamp(min_rpm, max_rpm);
    let rounded = ((clamped.saturating_add(50)) / 100) * 100;
    rounded.clamp(min_rpm, max_rpm)
}

/// Build a 91-byte HID feature report: report ID `0x00` + 90-byte Razer command frame.
fn build_report(cmd: u16, args: &[u8]) -> [u8; REPORT_LEN] {
    let mut buf = [0u8; REPORT_LEN];
    buf[0] = 0x00; // report id
    buf[1] = 0x00; // status = New
    buf[2] = TX_ID;
    // buf[3..5] = remaining_packets = 0, buf[5] = protocol_type = 0
    let len = args.len().min(80);
    buf[6] = len as u8;
    buf[7] = (cmd >> 8) as u8;
    buf[8] = (cmd & 0xFF) as u8;
    buf[9..9 + len].copy_from_slice(&args[..len]);
    // CRC is XOR of packet bytes 2..88 (report buffer bytes 3..89).
    let crc = buf[3..89].iter().fold(0u8, |acc, b| acc ^ b);
    buf[89] = crc;
    buf
}

fn parse_ec_temps(args: &[u8]) -> (Option<u8>, Option<u8>) {
    let believable = |c: u8| (1..=125).contains(&c).then_some(c);
    if args.len() >= 3 && args[0] == 2 {
        (believable(args[1]), believable(args[2]))
    } else {
        (None, None)
    }
}

fn open_path(path: &[u16]) -> Option<HandleGuard> {
    let h = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            0, // standard user can call HidD_SetFeature/GetFeature without GENERIC_READ|WRITE
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?
    };
    Some(HandleGuard(h))
}

fn hid_paths(hid: &HidApi) -> Vec<Vec<u16>> {
    let mut guid = GUID::zeroed();
    unsafe { (hid.get_hid_guid)(&mut guid) };
    let mut len = 0u32;
    let ok = unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &guid, None, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
    if ok != CR_SUCCESS || len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    let ok = unsafe { CM_Get_Device_Interface_ListW(&guid, None, &mut buf, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
    if ok != CR_SUCCESS {
        return Vec::new();
    }
    let mut paths = Vec::new();
    let mut start = 0;
    for (i, &ch) in buf.iter().enumerate() {
        if ch == 0 {
            if i > start {
                let mut p = buf[start..i].to_vec();
                p.push(0);
                paths.push(p);
            }
            start = i + 1;
        }
    }
    paths
}

fn exchange(hid: &HidApi, h: HANDLE, cmd: u16, args: &[u8]) -> Result<[u8; REPORT_LEN], ExchangeErr> {
    let req = build_report(cmd, args);
    let mut failures = 0u8;
    for _ in 0..MAX_ATTEMPTS {
        let sent = unsafe { (hid.set_feature)(h, req.as_ptr(), REPORT_LEN as u32) };
        if sent == 0 {
            return Err(ExchangeErr::Io);
        }
        std::thread::sleep(Duration::from_millis(2));
        let mut resp = [0u8; REPORT_LEN];
        resp[0] = 0x00;
        let got = unsafe { (hid.get_feature)(h, resp.as_mut_ptr(), REPORT_LEN as u32) };
        if got == 0 {
            return Err(ExchangeErr::Io);
        }
        // Synapse 4 streams Chroma 0x030B packets on the same control interface; skip mismatched frames.
        if (resp[2], resp[7], resp[8]) != (TX_ID, req[7], req[8]) {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        match resp[1] {
            0x02 => return Ok(resp),
            0x01 | 0x04 => std::thread::sleep(Duration::from_millis(12)), // Busy / Timeout
            0x05 => return Err(ExchangeErr::NotSupported),
            0x03 => {
                failures += 1;
                if failures >= 3 {
                    return Err(ExchangeErr::Failed);
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    Err(ExchangeErr::Failed)
}

fn read_mode_zones(hid: &HidApi, h: HANDLE) -> Result<(PerfMode, bool), ExchangeErr> {
    let r1 = exchange(hid, h, 0x0d82, &[0, 1, 0, 0])?;
    let r2 = exchange(hid, h, 0x0d82, &[0, 2, 0, 0])?;
    let m1 = (PerfMode::from_wire(r1[11]), r1[12] == 1);
    let m2 = (PerfMode::from_wire(r2[11]), r2[12] == 1);
    if m1 == m2 {
        return Ok(m1);
    }
    // Transient mismatch during mode change; re-read once.
    let r1 = exchange(hid, h, 0x0d82, &[0, 1, 0, 0])?;
    let _ = exchange(hid, h, 0x0d82, &[0, 2, 0, 0])?;
    Ok((PerfMode::from_wire(r1[11]), r1[12] == 1))
}

fn read_rpm(hid: &HidApi, h: HANDLE) -> Result<u16, ExchangeErr> {
    // Zone 2 keeps the manual set point cleanly even when EC overrides zone 1 on some models.
    let resp = match exchange(hid, h, 0x0d81, &[0, 2, 0]) {
        Err(ExchangeErr::NotSupported) => exchange(hid, h, 0x0d81, &[0, 1, 0])?,
        other => other?,
    };
    Ok(resp[11] as u16 * 100)
}

fn write_perf_and_fan(hid: &HidApi, h: HANDLE, perf: PerfMode, manual: bool) -> Result<(), ExchangeErr> {
    let fan_byte = if manual { 0x01 } else { 0x00 };
    for zone in [1u8, 2u8] {
        let _ = exchange(hid, h, 0x0d02, &[0x01, zone, perf.to_wire(), fan_byte])?;
    }
    Ok(())
}

/// Cached handle path to a verified Razer Blade HID control interface.
/// Opens the handle per command sequence and closes it immediately afterward.
pub struct Device {
    path: Vec<u16>,
    pid: u16,
}

impl Device {
    /// Locate a Razer Blade laptop HID control interface supporting `0x0d82`.
    pub fn detect() -> Option<Device> {
        let hid = hid_api()?;
        for path in hid_paths(hid) {
            let Some(guard) = open_path(&path) else { continue };
            let mut attrs = HidAttributes {
                size: std::mem::size_of::<HidAttributes>() as u32,
                vendor_id: 0,
                product_id: 0,
                version_number: 0,
            };
            if unsafe { (hid.get_attributes)(guard.0, &mut attrs) } == 0 {
                continue;
            }
            if attrs.vendor_id != RAZER_VID || !is_blade_pid(attrs.product_id) {
                continue;
            }
            let mut preparsed: *mut c_void = std::ptr::null_mut();
            if unsafe { (hid.get_preparsed)(guard.0, &mut preparsed) } == 0 || preparsed.is_null() {
                continue;
            }
            let mut caps = HidpCaps::default();
            let status = unsafe { (hid.get_caps)(preparsed, &mut caps) };
            unsafe { (hid.free_preparsed)(preparsed) };
            if status != HIDP_STATUS_SUCCESS || caps.feature_report_byte_length != REPORT_LEN as u16 {
                continue;
            }
            if exchange(hid, guard.0, 0x0d82, &[0, 1, 0, 0]).is_ok() {
                return Some(Device { path, pid: attrs.product_id });
            }
        }
        None
    }

    pub fn read(&self) -> Option<FanState> {
        let hid = hid_api()?;
        let guard = open_path(&self.path)?;
        let (perf, manual) = read_mode_zones(hid, guard.0).ok()?;
        let rpm = read_rpm(hid, guard.0).ok()?;
        let (cpu_c, gpu_c) = exchange(hid, guard.0, 0x0d85, &[0, 0, 0])
            .ok()
            .map_or((None, None), |r| parse_ec_temps(&r[9..]));
        let (min_rpm, max_rpm) = fan_range(self.pid);
        Some(FanState { pid: self.pid, perf, manual, rpm, min_rpm, max_rpm, cpu_c, gpu_c })
    }

    pub fn set_auto(&self) -> Option<FanState> {
        let hid = hid_api()?;
        let guard = open_path(&self.path)?;
        let perf = read_mode_zones(hid, guard.0).map(|(p, _)| p).unwrap_or(PerfMode::Balanced);
        write_perf_and_fan(hid, guard.0, perf, false).ok()?;
        drop(guard);
        std::thread::sleep(Duration::from_millis(50));
        self.read()
    }

    pub fn set_manual(&self, rpm: u16) -> Option<FanState> {
        let hid = hid_api()?;
        let (min_rpm, max_rpm) = fan_range(self.pid);
        let rpm = clamp_rpm(rpm, min_rpm, max_rpm);
        let guard = open_path(&self.path)?;
        let perf = read_mode_zones(hid, guard.0).map(|(p, _)| p).unwrap_or(PerfMode::Balanced);
        write_perf_and_fan(hid, guard.0, perf, true).ok()?;
        for zone in [1u8, 2u8] {
            let _ = exchange(hid, guard.0, 0x0d01, &[0x00, zone, (rpm / 100) as u8]).ok()?;
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(50));
        self.read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_crc_and_framing_match_live_capture() {
        let req = build_report(0x0d81, &[0, 2, 0]);
        assert_eq!(req.len(), 91);
        assert_eq!(req[0], 0x00); // report id
        assert_eq!(req[1], 0x00); // status New
        assert_eq!(req[2], 0x1F); // tx id
        assert_eq!(req[6], 3); // data_size
        assert_eq!(req[7], 0x0D); // command class
        assert_eq!(req[8], 0x81); // command id
        assert_eq!(&req[9..12], &[0, 2, 0]);
        // XOR of 0x03 ^ 0x0D ^ 0x81 ^ 0x00 ^ 0x02 ^ 0x00 = 0x8D
        assert_eq!(req[89], 0x03 ^ 0x0D ^ 0x81 ^ 0x02);
        assert_eq!(req[90], 0x00); // reserved
        assert_eq!(std::mem::size_of::<HidpCaps>(), 64);
    }

    #[test]
    fn rpm_clamping_and_100_step_rounding() {
        assert_eq!(clamp_rpm(1000, 4500, 5300), 4500);
        assert_eq!(clamp_rpm(6000, 4500, 5300), 5300);
        assert_eq!(clamp_rpm(4240, 3500, 5000), 4200);
        assert_eq!(clamp_rpm(4250, 3500, 5000), 4300);
        assert_eq!(clamp_rpm(4500, 3500, 5000), 4500);
        assert_eq!(fan_range(0x026D), (4500, 5300));
    }

    #[test]
    fn blade_pid_filter_excludes_mice() {
        assert!(is_blade_pid(0x026D)); // Blade 15 Advanced Early 2021
        assert!(is_blade_pid(0x029F)); // Blade 16
        assert!(!is_blade_pid(0x0098)); // DeathAdder Essential mouse
        assert!(!is_blade_pid(0x0518)); // headset / accessory
    }

    #[test]
    fn ec_temp_parsing_validates_sensor_count_and_bounds() {
        assert_eq!(parse_ec_temps(&[2, 0x48, 0x35]), (Some(72), Some(53)));
        assert_eq!(parse_ec_temps(&[2, 0, 130]), (None, None));
        assert_eq!(parse_ec_temps(&[1, 70, 50]), (None, None));
        assert_eq!(parse_ec_temps(&[2, 70]), (None, None));
    }
}
