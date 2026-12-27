//! Best-effort metadata extraction for physical iPhones from `devicectl` JSON.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IosDeviceMetadata {
    pub model: Option<String>,
    pub os_version: Option<String>,
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn version_string(value: &Value) -> Option<String> {
    non_empty(value.get("stringValue")).or_else(|| non_empty(Some(value)))
}

fn hardware_field<'a>(
    properties_hardware: Option<&'a Value>,
    legacy_hardware: Option<&'a Value>,
    key: &str,
) -> Option<&'a Value> {
    properties_hardware
        .and_then(|hardware| hardware.get(key))
        .filter(|value| !value.is_null())
        .or_else(|| {
            legacy_hardware
                .and_then(|hardware| hardware.get(key))
                .filter(|value| !value.is_null())
        })
}

/// Find a physical device by UDID in `xcrun devicectl list devices --json-output`
/// output and return its marketing name and OS version.
pub fn parse_devicectl_device_info(json: &str, udid: &str) -> Option<IosDeviceMetadata> {
    let root: Value = serde_json::from_str(json).ok()?;
    let devices = root.get("result")?.get("devices")?.as_array()?;
    for device in devices {
        let properties = device.get("properties");
        let properties_hardware = properties
            .and_then(|props| props.get("hardware"))
            .filter(|value| !value.is_null());
        let legacy_hardware = device
            .get("hardwareProperties")
            .filter(|value| !value.is_null());
        let Some(device_udid) =
            hardware_field(properties_hardware, legacy_hardware, "udid").and_then(Value::as_str)
        else {
            continue;
        };
        if !device_udid.eq_ignore_ascii_case(udid) {
            continue;
        }
        let model = non_empty(hardware_field(
            properties_hardware,
            legacy_hardware,
            "marketingName",
        ))
        .or_else(|| {
            non_empty(hardware_field(
                properties_hardware,
                legacy_hardware,
                "productType",
            ))
        });
        let software = properties.and_then(|props| props.get("software"));
        let os_version = software
            .and_then(|software| software.get("osVersionNumber"))
            .and_then(version_string)
            .or_else(|| {
                device
                    .get("deviceProperties")
                    .and_then(|props| props.get("osVersionNumber"))
                    .and_then(version_string)
            });
        if model.is_none() && os_version.is_none() {
            continue;
        }
        return Some(IosDeviceMetadata { model, os_version });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "result": {
        "devices": [
          {
            "identifier": "8D64F363-AF36-5D1D-A36E-2FBA040DFF11",
            "properties": {
              "hardware": {
                "platform": "iOS",
                "reality": "physical",
                "udid": "00008101-0000000000000001",
                "marketingName": "iPhone 12",
                "deviceType": "iPhone",
                "productType": "iPhone13,2"
              },
              "software": {
                "osVersionNumber": {
                  "components": [27, 2, 1, 0, 0],
                  "stringValue": "27.2.1"
                }
              },
              "state": { "name": "Test iPhone" }
            }
          },
          {
            "identifier": "SIM-1",
            "properties": {
              "hardware": {
                "platform": "iOS",
                "reality": "virtual",
                "udid": "OTHER"
              }
            }
          }
        ]
      }
    }"#;

    #[test]
    fn parses_marketing_name_and_os_version_case_insensitively() {
        let meta = parse_devicectl_device_info(SAMPLE, "00008101-0000000000000001").unwrap();
        assert_eq!(meta.model.as_deref(), Some("iPhone 12"));
        assert_eq!(meta.os_version.as_deref(), Some("27.2.1"));
    }

    #[test]
    fn handles_missing_fields_and_invalid_json() {
        assert!(parse_devicectl_device_info("not json", "X").is_none());
        assert!(parse_devicectl_device_info("{}", "X").is_none());
        assert!(parse_devicectl_device_info(SAMPLE, "MISSING").is_none());

        let minimal = r#"{
          "result": { "devices": [
            {
              "properties": {
                "hardware": { "udid": "U1" },
                "software": { "osVersionNumber": "18.4" }
              }
            }
          ] }
        }"#;
        let meta = parse_devicectl_device_info(minimal, "u1").unwrap();
        assert_eq!(meta.model, None);
        assert_eq!(meta.os_version.as_deref(), Some("18.4"));
    }

    #[test]
    fn falls_back_to_product_type_and_device_properties() {
        let legacy = r#"{
          "result": { "devices": [
            {
              "identifier": "U2",
              "hardwareProperties": { "udid": "U2", "productType": "iPhone14,2" },
              "deviceProperties": { "osVersionNumber": "17.5" }
            }
          ] }
        }"#;
        let meta = parse_devicectl_device_info(legacy, "U2").unwrap();
        assert_eq!(meta.model.as_deref(), Some("iPhone14,2"));
        assert_eq!(meta.os_version.as_deref(), Some("17.5"));
    }

    #[test]
    fn falls_back_when_properties_hardware_is_null_and_ignores_coredevice_identifier() {
        let mixed = r#"{
          "result": { "devices": [
            {
              "identifier": "CORE-UUID",
              "properties": { "hardware": null },
              "hardwareProperties": { "udid": "U3", "productType": "iPhone15,2" },
              "deviceProperties": { "osVersionNumber": { "stringValue": "18.1" } }
            },
            {
              "identifier": "U4",
              "properties": { "hardware": { "platform": "iOS" } }
            }
          ] }
        }"#;
        let meta = parse_devicectl_device_info(mixed, "u3").unwrap();
        assert_eq!(meta.model.as_deref(), Some("iPhone15,2"));
        assert_eq!(meta.os_version.as_deref(), Some("18.1"));
        assert!(parse_devicectl_device_info(mixed, "U4").is_none());
    }
}
