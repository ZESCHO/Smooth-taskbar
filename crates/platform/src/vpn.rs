//! The VPN connections that are set up in Windows, plus Cloudflare WARP via `warp-cli`.
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use windows::core::{Interface, Result};
use windows::Networking::Vpn::*;

pub const PAGE: &str = "ms-settings:network-vpn";
pub const WARP_NAME: &str = "Cloudflare WARP";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Vpn {
    pub name: String,
    pub connected: bool,
}

fn profiles() -> Result<(VpnManagementAgent, Vec<IVpnProfile>)> {
    let a = VpnManagementAgent::new()?;
    let all = a.GetProfilesAsync()?.join()?.into_iter().collect();
    Ok((a, all))
}

fn warp_exe() -> Option<PathBuf> {
    let std = PathBuf::from(r"C:\Program Files\Cloudflare\Cloudflare WARP\warp-cli.exe");
    if std.is_file() {
        return Some(std);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("warp-cli.exe")).find(|p| p.is_file())
}

fn parse_warp_connected(out: &str) -> bool {
    out.lines().any(|line| {
        let low = line.trim().to_ascii_lowercase();
        low.contains("connected") && !low.contains("disconnected") && !low.contains("connecting")
    })
}

fn warp_status(exe: &Path) -> Option<bool> {
    let out = Command::new(exe).arg("status").creation_flags(CREATE_NO_WINDOW).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    Some(parse_warp_connected(&text))
}

pub fn list() -> Vec<Vpn> {
    let one = |p: &IVpnProfile| {
        // Those of apps from the Store have a type of their own.
        let state = p.cast::<VpnNativeProfile>().and_then(|p| p.ConnectionStatus()).or_else(|_| p.cast::<VpnPlugInProfile>()?.ConnectionStatus());
        Some(Vpn { name: p.ProfileName().ok()?.to_string(), connected: state == Ok(VpnManagementConnectionStatus::Connected) })
    };
    let mut all: Vec<Vpn> = profiles().map_or(vec![], |(_, all)| all.iter().filter_map(one).collect());
    if !all.iter().any(|v| v.name == WARP_NAME) {
        if let Some(connected) = warp_exe().and_then(|exe| warp_status(&exe)) {
            all.push(Vpn { name: WARP_NAME.into(), connected });
        }
    }
    all
}

/// Whether that worked. It can take long, and somebody may have to approve it on a phone.
pub fn switch(name: &str, on: bool) -> bool {
    if name == WARP_NAME {
        let Some(exe) = warp_exe() else { return false };
        let Ok(st) = Command::new(&exe).arg(if on { "connect" } else { "disconnect" }).creation_flags(CREATE_NO_WINDOW).status() else {
            return false;
        };
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(200));
            if warp_status(&exe) == Some(on) {
                return true;
            }
        }
        return st.success();
    }
    let done = || {
        let (a, all) = profiles().ok()?;
        let p = all.into_iter().find(|p| p.ProfileName().is_ok_and(|n| n == name))?;
        let a = if on { a.ConnectProfileAsync(&p) } else { a.DisconnectProfileAsync(&p) };
        a.ok()?.join().ok()
    };
    done() == Some(VpnManagementErrorStatus::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warp_status_parser_distinguishes_states() {
        assert!(parse_warp_connected("Status update: Connected\n"));
        assert!(!parse_warp_connected("Status update: Disconnected\nReason: Manual Disconnection\n"));
        assert!(!parse_warp_connected("Status update: Connecting\n"));
        assert!(!parse_warp_connected(""));
    }
}
