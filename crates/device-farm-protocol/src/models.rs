//! Human-readable Apple device marketing names for `lockdownd` `ProductType`
//! hardware identifiers (e.g., `iPhone13,2` -> `iPhone 12`).

/// Returns the marketing name for an Apple `ProductType` identifier, or `None`
/// when the identifier is unknown or already human-readable.
pub fn apple_marketing_name(product_type: &str) -> Option<&'static str> {
    match product_type.trim() {
        // iPhone 8 / X / XR / XS
        "iPhone10,1" | "iPhone10,4" => Some("iPhone 8"),
        "iPhone10,2" | "iPhone10,5" => Some("iPhone 8 Plus"),
        "iPhone10,3" | "iPhone10,6" => Some("iPhone X"),
        "iPhone11,2" => Some("iPhone XS"),
        "iPhone11,4" | "iPhone11,6" => Some("iPhone XS Max"),
        "iPhone11,8" => Some("iPhone XR"),
        // iPhone 11 / SE (2nd gen)
        "iPhone12,1" => Some("iPhone 11"),
        "iPhone12,3" => Some("iPhone 11 Pro"),
        "iPhone12,5" => Some("iPhone 11 Pro Max"),
        "iPhone12,8" => Some("iPhone SE (2nd gen)"),
        // iPhone 12 series
        "iPhone13,1" => Some("iPhone 12 mini"),
        "iPhone13,2" => Some("iPhone 12"),
        "iPhone13,3" => Some("iPhone 12 Pro"),
        "iPhone13,4" => Some("iPhone 12 Pro Max"),
        // iPhone 13 series / SE (3rd gen)
        "iPhone14,2" => Some("iPhone 13 Pro"),
        "iPhone14,3" => Some("iPhone 13 Pro Max"),
        "iPhone14,4" => Some("iPhone 13 mini"),
        "iPhone14,5" => Some("iPhone 13"),
        "iPhone14,6" => Some("iPhone SE (3rd gen)"),
        // iPhone 14 series
        "iPhone14,7" => Some("iPhone 14"),
        "iPhone14,8" => Some("iPhone 14 Plus"),
        "iPhone15,2" => Some("iPhone 14 Pro"),
        "iPhone15,3" => Some("iPhone 14 Pro Max"),
        // iPhone 15 series
        "iPhone15,4" => Some("iPhone 15"),
        "iPhone15,5" => Some("iPhone 15 Plus"),
        "iPhone16,1" => Some("iPhone 15 Pro"),
        "iPhone16,2" => Some("iPhone 15 Pro Max"),
        // iPhone 16 series
        "iPhone17,1" => Some("iPhone 16 Pro"),
        "iPhone17,2" => Some("iPhone 16 Pro Max"),
        "iPhone17,3" => Some("iPhone 16"),
        "iPhone17,4" => Some("iPhone 16 Plus"),
        "iPhone17,5" => Some("iPhone 16e"),
        // iPhone 17 series
        "iPhone18,1" => Some("iPhone 17 Pro"),
        "iPhone18,2" => Some("iPhone 17 Pro Max"),
        "iPhone18,3" => Some("iPhone 17"),
        "iPhone18,4" => Some("iPhone Air"),
        // iPad (recent generations)
        "iPad11,1" | "iPad11,2" => Some("iPad mini (5th gen)"),
        "iPad11,3" | "iPad11,4" => Some("iPad Air (3rd gen)"),
        "iPad11,6" | "iPad11,7" => Some("iPad (8th gen)"),
        "iPad12,1" | "iPad12,2" => Some("iPad (9th gen)"),
        "iPad13,1" | "iPad13,2" => Some("iPad Air (4th gen)"),
        "iPad13,4" | "iPad13,5" | "iPad13,6" | "iPad13,7" => Some("iPad Pro 11\" (3rd gen)"),
        "iPad13,8" | "iPad13,9" | "iPad13,10" | "iPad13,11" => Some("iPad Pro 12.9\" (5th gen)"),
        "iPad13,16" | "iPad13,17" => Some("iPad Air (5th gen)"),
        "iPad13,18" | "iPad13,19" => Some("iPad (10th gen)"),
        "iPad14,1" | "iPad14,2" => Some("iPad mini (6th gen)"),
        "iPad14,3" | "iPad14,4" => Some("iPad Pro 11\" (4th gen)"),
        "iPad14,5" | "iPad14,6" => Some("iPad Pro 12.9\" (6th gen)"),
        "iPad14,8" | "iPad14,9" => Some("iPad Air 11\" (M2)"),
        "iPad14,10" | "iPad14,11" => Some("iPad Air 13\" (M2)"),
        "iPad16,1" | "iPad16,2" => Some("iPad mini (A17 Pro)"),
        "iPad16,3" | "iPad16,4" => Some("iPad Pro 11\" (M4)"),
        "iPad16,5" | "iPad16,6" => Some("iPad Pro 13\" (M4)"),
        _ => None,
    }
}

/// Returns the human-friendly marketing name when `model` is a known Apple
/// `ProductType` identifier, or returns `model` unchanged otherwise.
pub fn display_model_name(model: &str) -> &str {
    apple_marketing_name(model).unwrap_or(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_iphone_and_ipad_identifiers() {
        assert_eq!(apple_marketing_name("iPhone13,2"), Some("iPhone 12"));
        assert_eq!(apple_marketing_name("iPhone14,5"), Some("iPhone 13"));
        assert_eq!(apple_marketing_name("iPhone15,2"), Some("iPhone 14 Pro"));
        assert_eq!(apple_marketing_name("iPhone16,1"), Some("iPhone 15 Pro"));
        assert_eq!(apple_marketing_name("iPhone17,1"), Some("iPhone 16 Pro"));
        assert_eq!(apple_marketing_name("iPad16,3"), Some("iPad Pro 11\" (M4)"));
        assert_eq!(display_model_name("iPhone13,2"), "iPhone 12");
        assert_eq!(display_model_name("Pixel 8"), "Pixel 8");
        assert_eq!(display_model_name("iPhone99,1"), "iPhone99,1");
    }
}
