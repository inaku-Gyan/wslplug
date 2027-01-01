use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    Unshared,
    Shared,
    Attached,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Device {
    pub instance_id: String,
    pub description: String,
    pub bus_id: Option<String>,
    pub persisted_guid: Option<String>,
    #[serde(rename = "ClientIPAddress", alias = "ClientIpAddress")]
    pub client_ip_address: Option<String>,
    pub is_forced: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UsbipdState {
    devices: Vec<Device>,
}

pub fn parse_state(bytes: &[u8]) -> Result<Vec<Device>, String> {
    let mut state: UsbipdState =
        serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|error| format!("无法解析 usbipd state 的 JSON：{error}"))?;
    state.devices.sort_by_key(|device| {
        (
            device.bus_id.is_none(),
            device.bus_id.as_deref().and_then(bus_numbers),
        )
    });
    Ok(state.devices)
}

impl Device {
    pub fn bus(&self) -> Option<&str> {
        self.bus_id
            .as_deref()
            .filter(|value| bus_numbers(value).is_some())
    }

    pub fn attached(&self) -> bool {
        self.client_ip_address.is_some()
    }

    pub fn state(&self) -> DeviceState {
        if self.attached() {
            DeviceState::Attached
        } else if self.persisted_guid.is_some() {
            DeviceState::Shared
        } else {
            DeviceState::Unshared
        }
    }

    pub fn share_guid(&self) -> Option<&str> {
        self.persisted_guid.as_deref().filter(|guid| is_guid(guid))
    }

    pub fn vid_pid(&self) -> Option<String> {
        let id = self.instance_id.split('\\').nth(1)?.to_ascii_uppercase();
        let (vid, pid) = id.strip_prefix("VID_")?.split_once("&PID_")?;
        let pid = pid.get(..4)?;
        if vid.len() == 4
            && vid
                .bytes()
                .chain(pid.bytes())
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Some(format!("{vid}:{pid}").to_ascii_lowercase());
        }
        None
    }
}

fn bus_numbers(value: &str) -> Option<(u8, u8)> {
    let (bus, port) = value.split_once('-')?;
    let number = |part: &str| {
        if part.starts_with('0') || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse::<u8>()
            .ok()
            .filter(|part| (1..=99).contains(part))
    };
    Some((number(bus)?, number(port)?))
}

pub fn is_guid(value: &str) -> bool {
    let value = value
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or(value);
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usbipd_client_ip_marks_a_connected_device_as_attached() {
        let devices = parse_state(
            br#"{"Devices":[
            {"InstanceId":"USB\\VID_1A86&PID_7523\\A","Description":"Test USB","BusId":"1-4",
             "PersistedGuid":"21437641-289b-4ccc-a64d-497f52487564","ClientIPAddress":"172.23.0.2",
             "IsForced":false,"StubInstanceId":null}
        ]}"#,
        )
        .unwrap();
        assert_eq!(devices[0].client_ip_address.as_deref(), Some("172.23.0.2"));
        assert_eq!(devices[0].state(), DeviceState::Attached);
    }

    #[test]
    fn offline_share_keeps_its_identity_without_a_bus_address() {
        let devices = parse_state(
            br#"{"Devices":[
            {"InstanceId":"USB\\VID_1A86&PID_7523\\A","Description":"Test USB","BusId":null,
             "PersistedGuid":"21437641-289b-4ccc-a64d-497f52487564","ClientIPAddress":null,
             "IsForced":false,"StubInstanceId":null}
        ]}"#,
        )
        .unwrap();
        let device = &devices[0];
        assert_eq!(device.vid_pid().as_deref(), Some("1a86:7523"));
        assert!(device.persisted_guid.as_deref().is_some_and(is_guid));
        assert_eq!(device.bus(), None);
    }

    #[test]
    fn rejects_invalid_parameters_for_elevated_commands() {
        assert!(bus_numbers("12-4").is_some());
        assert!(bus_numbers("IncompatibleHub").is_none());
        assert!(bus_numbers("1-2 --force").is_none());
        assert!(!is_guid("21437641-289b-4ccc-a64d-497f52487564 --all"));
    }
}
